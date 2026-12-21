//! Apply a change to a workspace yaml without reformatting the rest of it.
//!
//! The change is the difference between two parsed mappings. Each edit finds
//! its span in the parsed source and rewrites only that span, so comments,
//! quoting and layout elsewhere survive.
//!
//! Editing YAML as text goes wrong in layouts nobody thought of, and this file
//! belongs to the user. So the result is parsed again and must equal the
//! intended mapping, or nothing is written.
//!
//! The only public entry is [`apply_diff`].

use super::yaml_render::{
    INDENT_STEP, is_nested, render_as_quoted, render_children, render_entry, render_flow,
    render_inline,
};
use std::path::Path;
use yaml_serde::{Mapping, Value};
use yamlpath::{Component, Document, Feature, Route};

/// One change: the keys leading to an entry, and its new value. `None` removes
/// the entry.
struct Edit {
    route: Vec<String>,
    value: Option<Value>,
}

/// Compute the minimal edit list that turns `before` into `after`
/// and apply it to `source`. Returns the source unchanged when
/// the diff is empty.
pub(super) fn apply_diff(
    path: &Path,
    source: &str,
    before: &Mapping,
    after: &Mapping,
) -> Result<Vec<u8>, crate::Error> {
    let mut edits = Vec::new();
    diff_into(before, after, &[], path, &mut edits)?;
    if edits.is_empty() {
        return Ok(source.as_bytes().to_vec());
    }
    let crlf = source.contains("\r\n");
    let mut text = source.replace("\r\n", "\n");
    for edit in &edits {
        text = apply_edit(&text, edit, before, after).map_err(|e| yp_err(path, e))?;
    }
    let intended = match yaml_serde::from_str::<Value>(&text) {
        Ok(Value::Mapping(written)) => written == *after,
        Ok(written) => written.is_null() && after.is_empty(),
        Err(_) => false,
    };
    if !intended {
        let changed = edits.iter().filter_map(|edit| edit.route.first());
        let changed: std::collections::BTreeSet<_> = changed.map(String::as_str).collect();
        return Err(yp_err(
            path,
            format!(
                "changing `{}` would damage the rest of the file, so nothing was written; edit it by hand",
                Vec::from_iter(changed).join("`, `")
            ),
        ));
    }
    Ok(if crlf {
        text.replace('\n', "\r\n")
    } else {
        text
    }
    .into_bytes())
}

/// Walk `before` and `after` recursively, pushing an `Edit` for every
/// structural difference. Non-string keys cause a hard error rather than
/// silent data loss. Removals come last, so a map whose only entry is replaced
/// never runs empty and loses its place.
fn diff_into(
    before: &Mapping,
    after: &Mapping,
    route: &[String],
    path: &Path,
    out: &mut Vec<Edit>,
) -> Result<(), crate::Error> {
    let at = |key: &str| [route, &[key.to_string()]].concat();
    for (k, after_v) in after {
        let key = key_str(path, k)?;
        let before_v = before.get(k);
        if before_v == Some(after_v) {
            continue;
        }
        match (before_v.and_then(Value::as_mapping), after_v.as_mapping()) {
            (Some(bm), Some(am)) if !bm.is_empty() && !am.is_empty() => {
                diff_into(bm, am, &at(key), path, out)?;
            }
            _ => out.push(Edit {
                route: at(key),
                value: Some(after_v.clone()),
            }),
        }
    }
    for k in before.keys() {
        let key = key_str(path, k)?;
        if !after.contains_key(k) {
            out.push(Edit {
                route: at(key),
                value: None,
            });
        }
    }
    Ok(())
}

fn apply_edit(
    source: &str,
    edit: &Edit,
    before: &Mapping,
    after: &Mapping,
) -> Result<String, String> {
    let doc = Document::new(source).map_err(|e| e.to_string())?;
    let mut text = source.to_string();

    // An entry inside `{…}` has no line of its own, so the outermost `{…}`
    // around it is written again as a whole.
    for depth in 0..edit.route.len() {
        let route = &edit.route[..depth];
        let Some(parent) = value_at(&doc, route)? else {
            break;
        };
        if is_flow(&doc, &parent) {
            let value = lookup(after, route).ok_or("no such entry")?;
            let spaced = is_spaced(&doc, &parent);
            text.replace_range(span(&parent), &render_flow(&value, spaced));
            return Ok(text);
        }
    }

    let (key, parents) = edit.route.split_last().ok_or("empty route")?;
    let Some(old) = lookup(before, &edit.route) else {
        let value = edit.value.as_ref().ok_or("no such entry")?;
        let (at, indent) = if parents.is_empty() {
            (source.len(), 0)
        } else {
            let parent = value_at(&doc, parents)?.ok_or("no such entry")?;
            let at = line_end(source, content_end(&doc, &parent));
            (at, column(&parent))
        };
        insert_lines(&mut text, at, &render_entry(key, value, indent));
        return Ok(text);
    };

    let key = doc
        .query_key_only(&route(&edit.route))
        .map_err(|e| e.to_string())?;
    let key_end = key.location.byte_span.1;
    let feature = value_at(&doc, &edit.route)?;
    // An alias resolves to its anchor, which is some other entry's text.
    if feature.as_ref().is_some_and(|f| span(f).start < key_end) {
        return Err(format!("`{}` is a YAML alias", edit.route.join(".")));
    }
    let Some(value) = &edit.value else {
        let end = feature.map_or(key_end, |feature| content_end(&doc, &feature));
        let start = key.location.byte_span.0 - column(&key);
        text.replace_range(start..next_line(source, end), "");
        return Ok(text);
    };

    match feature {
        Some(feature) if is_flow(&doc, &feature) && is_nested(value) => {
            let spaced = is_spaced(&doc, &feature);
            text.replace_range(span(&feature), &render_flow(value, spaced));
        }
        Some(feature) if is_nested(&old) && !is_flow(&doc, &feature) => {
            let end = content_end(&doc, &feature);
            let indent = column(&feature);
            if let (Value::Sequence(old), Value::Sequence(new)) = (&old, value)
                && new.len() > old.len()
                && new.starts_with(old)
            {
                let added = Value::Sequence(new[old.len()..].to_vec());
                let added = render_children(&added, indent);
                insert_lines(&mut text, line_end(source, end), &added);
                return Ok(text);
            }
            let start = span(&feature).start - indent;
            if is_nested(value) {
                text.replace_range(start..end, render_children(value, indent).trim_end());
                return Ok(text);
            }
            // The old value's lines go, and the new one sits on the key's
            // line, ahead of any comment there.
            text.replace_range(start..next_line(source, end), "");
            let line = &source[key_end..line_end(source, key_end)];
            let line = line.find(" #").map_or(line, |at| &line[..at]);
            let at = key_end + line.trim_end().len();
            text.insert_str(at, &format!(" {}", render_inline(value)));
        }
        Some(feature) if !is_nested(value) => {
            let old = span(&feature).start..content_end(&doc, &feature);
            let value = render_as_quoted(value, &source[old.clone()]);
            text.replace_range(old, &value);
        }
        None if !is_nested(value) => {
            let colon = source[key_end..].find(':').ok_or("no value")?;
            let value = format!(" {}", render_inline(value));
            text.insert_str(key_end + colon + 1, &value);
        }
        // A scalar, or nothing, becomes a nested block under the key.
        feature => {
            let mut at = line_end(source, key_end);
            if let Some(feature) = feature {
                let end = content_end(&doc, &feature);
                let start = source[..span(&feature).start].trim_end_matches(' ').len();
                at = line_end(source, end) - (end - start);
                text.replace_range(start..end, "");
            }
            let children = render_children(value, column(&key) + INDENT_STEP);
            insert_lines(&mut text, at, &children);
        }
    }
    Ok(text)
}

/// Whether a value is written as `{…}` or `[…]`.
fn is_flow(doc: &Document, feature: &Feature<'_>) -> bool {
    doc.extract(feature).starts_with(['{', '['])
}

/// Whether a `{…}` or `[…]` value has space inside its brackets. An empty one
/// doesn't say, and pnpm fills it as `{ a: 1 }`.
fn is_spaced(doc: &Document, feature: &Feature<'_>) -> bool {
    doc.extract(feature)[1..].starts_with([' ', '\n', '}', ']'])
}

fn route(keys: &[String]) -> Route<'static> {
    Route::from(
        keys.iter()
            .cloned()
            .map(Component::from)
            .collect::<Vec<_>>(),
    )
}

/// The value at `keys` in the source, or `None` when it is absent or empty.
fn value_at<'a>(doc: &'a Document, keys: &[String]) -> Result<Option<Feature<'a>>, String> {
    if keys.is_empty() {
        return Ok(doc.top_feature().ok());
    }
    doc.query_exact(&route(keys)).map_err(|e| e.to_string())
}

fn lookup(map: &Mapping, keys: &[String]) -> Option<Value> {
    keys.iter()
        .try_fold(Value::Mapping(map.clone()), |at, key| {
            at.as_mapping()?.get(key.as_str()).cloned()
        })
}

fn span(feature: &Feature<'_>) -> std::ops::Range<usize> {
    feature.location.byte_span.0..feature.location.byte_span.1
}

fn column(feature: &Feature<'_>) -> usize {
    feature.location.point_span.0.1
}

fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |len| at + len)
}

fn next_line(text: &str, at: usize) -> usize {
    (line_end(text, at) + 1).min(text.len())
}

/// Where the last line of a value's own content ends. The parser counts the
/// blank lines and comments after a block as part of it, but those describe
/// what comes next.
fn content_end(doc: &Document, feature: &Feature<'_>) -> usize {
    let range = span(feature);
    let mut end = range.end;
    loop {
        end = range.start + doc.source()[range.start..end].trim_end().len();
        let line = doc.source()[range.start..end]
            .rfind('\n')
            .map(|at| range.start + at + 1);
        let Some(line) = line else { return end };
        let text = &doc.source()[line..end];
        let comment = line + (text.len() - text.trim_start().len());
        if !text.trim_start().starts_with('#') || !doc.offset_inside_comment(comment) {
            return end;
        }
        end = line;
    }
}

/// Insert whole `lines` after the line ending at `at`.
fn insert_lines(text: &mut String, at: usize, lines: &str) {
    let lines = lines.trim_end_matches('\n');
    if at == text.len() && (text.is_empty() || text.ends_with('\n')) {
        text.push_str(lines);
        text.push('\n');
    } else {
        text.insert_str(at, &format!("\n{lines}"));
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
}

/// Extract a string view of a mapping key, erroring out for any
/// non-string variant. yaml_serde mappings allow non-string keys
/// in principle but every workspace-yaml shape aube edits uses
/// string keys exclusively, and silently dropping anything else
/// would lose data on the rewrite.
fn key_str<'a>(path: &Path, value: &'a Value) -> Result<&'a str, crate::Error> {
    match value {
        Value::String(s) => Ok(s.as_str()),
        other => Err(yp_err(
            path,
            format!("workspace yaml mapping key must be a string, got {other:?}"),
        )),
    }
}

fn yp_err(path: &Path, msg: String) -> crate::Error {
    crate::Error::YamlEdit(path.to_path_buf(), msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(text: &str) -> Value {
        yaml_serde::from_str(text).unwrap()
    }

    fn mapping(text: &str) -> Mapping {
        yaml(text).as_mapping().cloned().unwrap_or_default()
    }

    /// Put `value` at the dotted `route`, or remove what is there.
    fn set(map: &mut Mapping, route: &str, value: Option<&str>) {
        match (route.split_once('.'), value) {
            (Some((key, rest)), _) => {
                let mut child = map.get(key).and_then(Value::as_mapping).cloned();
                set(child.get_or_insert_default(), rest, value);
                map.insert(key.into(), Value::Mapping(child.unwrap_or_default()));
            }
            (None, Some(value)) => {
                map.insert(route.into(), yaml(value));
            }
            (None, None) => {
                map.shift_remove(route);
            }
        }
    }

    /// Dotted routes and their new values.
    type Changes<'a> = &'a [(&'a str, Option<&'a str>)];

    fn edit(source: &str, changes: Changes) -> Result<String, crate::Error> {
        let before = mapping(source);
        let mut after = before.clone();
        for (route, value) in changes {
            set(&mut after, route, *value);
        }
        apply_diff(Path::new("w.yaml"), source, &before, &after)
            .map(|bytes| String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn rewrites_only_the_entry_that_changed() {
        #[rustfmt::skip]
        let rows: &[(&str, Changes, &str)] = &[
            // A one-line map stays on one line, with its own spacing.
            ("catalog: {}\n", &[("catalog.a", Some("^1"))], "catalog: { a: ^1 }\n"),
            ("catalog: {a: ^1} # pins\n", &[("catalog.b", Some("^2"))], "catalog: {a: ^1, b: ^2} # pins\n"),
            ("catalog: { a: ^1, b: ^2 }\n", &[("catalog.a", None)], "catalog: { b: ^2 }\n"),
            ("catalogs: {x: {a: ^1}}\n", &[("catalogs.x.b", Some("'^1,^2'"))], "catalogs: {x: {a: ^1, b: '^1,^2'}}\n"),
            ("list: [a]\n", &[("list", Some("[a, b]"))], "list: [a, b]\n"),
            // The last entry can make way for another, and leave none.
            ("patched:\n  a: 1.patch\nx: 1\n", &[("patched.a", None), ("patched.b", Some("2.patch"))], "patched:\n  b: 2.patch\nx: 1\n"),
            ("catalog: # pins\n  a: ^1\nx: 1\n", &[("catalog.a", None)], "catalog: {} # pins\nx: 1\n"),
            ("catalog:\n\n# next\nx: 1\n", &[("catalog.a", Some("^1"))], "catalog:\n  a: ^1\n\n# next\nx: 1\n"),
            // Comments after a value describe what follows it.
            ("list:\n- a # one\n\n# next\nx: 1\n", &[("list", Some("[a, b]"))], "list:\n- a # one\n- b\n\n# next\nx: 1\n"),
            ("list:\n  - a\n\n# next\nx: 1\n", &[("list", None)], "\n# next\nx: 1\n"),
            ("catalog:\n    a: \"^1\" # why\n\n# end", &[("catalog.a", Some("^2"))], "catalog:\n    a: \"^2\" # why\n\n# end"),
            ("a: 1\r\n# end\r\n", &[("b.c", Some("2"))], "a: 1\r\n# end\r\nb:\r\n  c: 2\r\n"),
        ];
        for (source, changes, expected) in rows {
            assert_eq!(edit(source, changes).unwrap(), *expected, "from {source:?}");
        }
    }

    /// Every way a file may lay out `catalog`, between every kind of
    /// neighbour, under every kind of change. [`apply_diff`] checks that the
    /// result parses to the intended mapping, so here it only has to succeed
    /// and keep the comments that aren't part of `catalog`.
    #[test]
    fn every_layout_takes_every_edit() {
        let before = &[
            "",
            "# keep top\n",
            "---\n",
            "packages:\n- a # keep a\n- b\n\n",
            "packages:\n  - a # keep a\n  # keep b\n  - b\n",
            "packages: [a, b] # keep ab\n",
        ];
        let catalogs = &[
            "",
            "catalog:\n",
            "catalog: ~\n",
            "catalog:\n  # react: ^18.0.0\n",
            "catalog: {}\n",
            "catalog: {react: ^18.0.0}\n",
            "catalog: { react: ^18.0.0, vue: ^3.0.0 } # pins\n",
            "catalog: {\n  react: ^18.0.0,\n  vue: ^3.0.0,\n}\n",
            "catalog:\n  react: ^18.0.0\n",
            "catalog:\n    react: ^18.0.0\n    vue: ^3.0.0\n",
            "catalog:\n  # ui\n  react: ^18.0.0 # pinned\n\n  # more\n",
            "catalog: &pins\n  react: ^18.0.0\n",
            "catalog:\n  react: >-\n    ^18.0.0\n",
            "'catalog' :\n  \"react\" : '^18.0.0'\n",
            "catalogs:\n  evens:\n    react: ^18.0.0\ncatalog:\n  react: ^18.0.0\n",
            "catalogs: {evens: {react: ^18.0.0}}\ncatalog:\n  react: ^18.0.0\n",
        ];
        let after = &[
            "",
            "\n\n",
            "\n# keep end\n",
            "# keep end\n",
            "hoist: true\n",
            "\n# keep next\nhoist: true\n",
        ];
        let edits: &[Changes] = &[
            &[("catalog.lodash", Some("^4.0.0"))],
            &[("catalog.@s/x", Some("'>=1, <2'"))],
            &[("catalog.x", Some("^1,^2"))],
            &[("catalog.react", Some("^19.0.0"))],
            &[("catalog.react", Some("'^1,^2 || {a}'"))],
            &[("catalog.react", None)],
            &[("catalog.react", None), ("catalog.lodash", Some("^4.0.0"))],
            &[("catalog", None)],
            &[("catalogs.odds", Some("{vue: ^3.0.0}"))],
            &[("catalogs.evens.vue", Some("^3.0.0"))],
            &[("packages", Some("[a, b, 'c/*']"))],
            &[("packages", Some("[b]"))],
            &[("packages", Some("[]"))],
            &[("allowBuilds", Some("{esbuild: true, '@swc/core': false}"))],
            &[("nodeLinker", Some("hoisted"))],
            &[(
                "ext.a@1",
                Some("{dependencies: {b: '1'}, files: [x, {y: [z]}]}"),
            )],
        ];
        let files = before.iter().flat_map(|before| {
            catalogs
                .iter()
                .flat_map(move |catalog| after.iter().map(move |after| (before, catalog, after)))
        });
        for (index, (before, catalog, next)) in files.enumerate() {
            let source = format!("{before}{catalog}{next}");
            // Each line ending meets every layout, every neighbour and every
            // edit, though not every combination of the three.
            let source = match (index + index / after.len()) % 3 {
                0 => source,
                1 => source.replace('\n', "\r\n"),
                _ => source.trim_end().to_string(),
            };
            for changes in edits {
                let written = edit(&source, changes)
                    .unwrap_or_else(|e| panic!("{e:?}\n{changes:?} in:\n{source}"));
                let kept = |text: &str| text.matches("# keep").count();
                // A rewritten list loses the comments between its items.
                let in_list = changes[0].0 == "packages" && before.starts_with("packages:\n");
                let shortened = in_list && !changes[0].1.unwrap_or_default().contains('c');
                assert!(
                    kept(&written) + if shortened { kept(before) } else { 0 } >= kept(&source),
                    "{changes:?} lost a comment in:\n{source}\nwrote:\n{written}"
                );
            }
        }
    }

    #[test]
    fn refuses_an_edit_that_would_change_something_else() {
        for source in [
            // `b` is `a`'s text, and `a` must not change.
            "catalogs:\n  a: &pins\n    react: ^18\n  b: *pins\n",
            // Nothing may follow the end of a document.
            "catalogs:\n  b:\n    react: ^18\n...\n# end\n",
        ] {
            let changes = [("catalogs.b.vue", Some("^3")), ("hoist", Some("true"))];
            let refusal = edit(source, &changes).expect_err(source);
            assert!(format!("{refusal:?}").contains("catalogs"), "{refusal:?}");
        }
    }
}
