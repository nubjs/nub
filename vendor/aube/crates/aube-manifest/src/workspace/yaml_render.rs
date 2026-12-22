//! Write workspace settings as YAML, for a new file or for the parts of an
//! existing one that `yaml_patch` replaces.

use yaml_serde::Value;

/// Indentation step new entries are rendered with. Two spaces
/// matches pnpm's canonical workspace yaml layout. Reading the
/// step from the source (so an existing four-space file stays
/// four-space) is left for a later pass — every aube install
/// plus existing pnpm workspaces use two.
pub(super) const INDENT_STEP: usize = 2;

/// Render a whole file.
pub(super) fn render_document(settings: &yaml_serde::Mapping) -> String {
    if settings.is_empty() {
        return "{}\n".to_string();
    }
    render_children(&Value::Mapping(settings.clone()), 0)
}

/// Whether a value is a collection with something in it, which a block layout
/// puts on the lines below its key.
pub(super) fn is_nested(value: &Value) -> bool {
    match value {
        Value::Mapping(map) => !map.is_empty(),
        Value::Sequence(items) => !items.is_empty(),
        _ => false,
    }
}

/// Render a value for the rest of a block line.
pub(super) fn render_inline(value: &Value) -> String {
    match value {
        Value::String(text) if text.contains(|c: char| c.is_control()) => {
            serde_json::json!(text).to_string()
        }
        Value::Mapping(_) | Value::Sequence(_) => render_flow(value, true),
        scalar => render_scalar(scalar),
    }
}

/// Like [`render_inline`], keeping the quotes that `old` had.
pub(super) fn render_as_quoted(value: &Value, old: &str) -> String {
    match value {
        Value::String(text) if old.starts_with('"') => serde_json::json!(text).to_string(),
        Value::String(text)
            if old.starts_with('\'') && !text.contains(|c: char| c.is_control()) =>
        {
            format!("'{}'", text.replace('\'', "''"))
        }
        _ => render_inline(value),
    }
}

/// Render a value inside `{…}` or `[…]`. A string that is safe in a block can
/// still end early in here, so it is quoted when it holds one of the
/// characters that separate or close.
pub(super) fn render_flow(value: &Value, spaced: bool) -> String {
    let wrap = |open: char, items: Vec<String>, close: char| {
        let pad = if spaced && !items.is_empty() { " " } else { "" };
        format!("{open}{pad}{}{pad}{close}", items.join(", "))
    };
    let flow = |value: &Value| render_flow(value, spaced);
    match value {
        Value::Mapping(map) => {
            let items = map.iter().map(|(k, v)| format!("{}: {}", flow(k), flow(v)));
            wrap('{', items.collect(), '}')
        }
        Value::Sequence(items) => wrap('[', items.iter().map(flow).collect(), ']'),
        Value::String(text) if text.contains([',', '[', ']', '{', '}']) => {
            render_as_quoted(value, "'")
        }
        scalar => render_inline(scalar),
    }
}

/// Render `<key>: <value>` as block-style YAML lines, each
/// indented by `indent` spaces. Non-empty collections nest below the
/// key; everything else is emitted as a scalar after the colon.
pub(super) fn render_entry(key: &str, value: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let key = render_inline(&Value::from(key));
    if is_nested(value) {
        let children = render_children(value, indent + INDENT_STEP);
        format!("{pad}{key}:\n{children}")
    } else {
        format!("{pad}{key}: {}\n", render_inline(value))
    }
}

/// Render the entries of a non-empty mapping or sequence as block lines at
/// `indent`.
pub(super) fn render_children(value: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    match value {
        Value::Mapping(map) => map
            .iter()
            .map(|(key, value)| match key {
                Value::String(key) => render_entry(key, value, indent),
                other => render_entry(&render_scalar(other), value, indent),
            })
            .collect(),
        Value::Sequence(items) => items
            .iter()
            .map(|item| {
                // A nested collection starts beside the dash and keeps its
                // other lines inside the item.
                let item = if is_nested(item) {
                    render_children(item, indent + INDENT_STEP)
                } else {
                    render_inline(item)
                };
                format!("{pad}- {}\n", item.trim())
            })
            .collect(),
        scalar => format!("{pad}{}\n", render_inline(scalar)),
    }
}

/// Re-serialize a single scalar through yaml_serde so YAML
/// quoting (escapes, leading-special-char handling) matches what
/// the rest of the file already uses: `b@2.0.0` stays bare (`@` is
/// reserved only at the *start* of a scalar), `@scope/pkg` is quoted.
fn render_scalar(value: &Value) -> String {
    let raw = yaml_serde::to_string(value).unwrap_or_default();
    raw.trim_end().to_string()
}
