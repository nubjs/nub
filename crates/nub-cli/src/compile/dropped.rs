//! `--drop`: take the `console` calls or the `debugger` statements out of a module.
//!
//! Oxc's minifier can do it too, but it writes the rest of the code anew for that. Here all
//! else stays as it is in the source, with or without `--minify`, and what only a dropped
//! call used is unused when the bundler looks for that.

use std::borrow::Cow;

use oxc_ast::ast::{CallExpression, ChainElement, DebuggerStatement, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, SourceType, Span};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts};
use super::parsed::Parsed;
use super::scope;

#[derive(Debug, Clone, Copy)]
pub struct Dropped {
    pub console: bool,
    pub debugger: bool,
}

impl Plugin for Dropped {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:dropped")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let (typescript, jsx) = match args.module_type {
            ModuleType::Js => (false, false),
            ModuleType::Jsx => (false, true),
            ModuleType::Ts => (true, false),
            ModuleType::Tsx => (true, true),
            _ => return Ok(None),
        };
        let source_type = SourceType::from_path(clean_url(args.id))
            .unwrap_or_else(|_| SourceType::mjs())
            .with_typescript(typescript)
            .with_jsx(jsx);
        Ok(self
            .without(source_type, args.code)
            .map(|code| HookTransformOutput {
                code: Some(code),
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }))
    }
}

impl Dropped {
    fn without(self, source_type: SourceType, source: &str) -> Option<String> {
        if !(self.console && source.contains("console")
            || self.debugger && source.contains("debugger"))
        {
            return None;
        }
        let parsed = Parsed::of(source, source_type);
        if parsed.syntax().panicked {
            return None;
        }
        let mut uses = Uses {
            dropped: self,
            scoping: parsed.names(),
            found: Vec::new(),
        };
        uses.visit_program(parsed.program());
        let edits: Vec<_> = uses
            .found
            .into_iter()
            .map(|(span, instead)| {
                let (at, end) = (span.start as usize, span.end as usize);
                SourceEdit {
                    at,
                    replacing: end - at,
                    text: in_its_place(&source[at..end], instead),
                }
            })
            .collect();
        (!edits.is_empty()).then(|| apply_source_inserts(source, edits))
    }
}

struct Uses<'s> {
    dropped: Dropped,
    scoping: &'s Scoping,
    found: Vec<(Span, &'static str)>,
}

impl<'a> Visit<'a> for Uses<'_> {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        let call = match it {
            Expression::CallExpression(call) => Some(call),
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::CallExpression(call) => Some(call),
                _ => None,
            },
            _ => None,
        };
        if self.dropped.console && call.is_some_and(|call| self.is_of_console(call)) {
            // Unlike `void 0`, right wherever a call is: `console.log(a).b`.
            self.found.push((it.span(), "undefined"));
        } else {
            walk::walk_expression(self, it);
        }
    }

    fn visit_debugger_statement(&mut self, it: &DebuggerStatement) {
        if self.dropped.debugger {
            self.found.push((it.span, ";"));
        }
    }
}

impl Uses<'_> {
    fn is_of_console(&self, call: &CallExpression<'_>) -> bool {
        let member = call.callee.as_member_expression();
        let name = member.and_then(|member| member.object().get_identifier_reference());
        name.is_some_and(|name| name.name == "console" && scope::is_free(self.scoping, name))
    }
}

/// `instead`, with as many lines as `text` has and as wide, so that all that follows keeps
/// its position.
fn in_its_place(text: &str, instead: &str) -> String {
    let mut widths = text.split('\n').map(|line| line.encode_utf16().count());
    let mut out = format!("{instead:<0$}", widths.next().unwrap_or_default());
    for width in widths {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', width));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn without(console: bool, debugger: bool, source: &str) -> String {
        Dropped { console, debugger }
            .without(SourceType::tsx(), source)
            .unwrap_or_else(|| source.to_string())
    }

    #[test]
    fn a_dropped_call_leaves_everything_else_in_its_place() {
        for (source, wanted) in [
            (
                "a\nconsole.log(b, c())\nd();",
                "a\nundefined          \nd();",
            ),
            (
                "if (a) console.warn(`é ${b}`); else c();",
                "if (a) undefined             ; else c();",
            ),
            (
                "const x = console.table(\n  rows,\n), y = 1;",
                "const x = undefined     \n       \n , y = 1;",
            ),
            (
                "f(console?.log?.(1), console['error'](2).z);",
                "f(undefined        , undefined          .z);",
            ),
            (
                "const f = () => console.log(console.log(1));",
                "const f = () => undefined                  ;",
            ),
        ] {
            assert_eq!(without(true, false, source), wanted);
        }
    }

    #[test]
    fn only_a_call_of_the_real_console_is_dropped() {
        for source in [
            "function report(console) { console.log(1); }",
            "import { console } from './own.js'; console.log(1);",
            "const log = console.log; log(1); console.log.call(console, 1);",
            "my.console.log(1); debugger;",
        ] {
            assert_eq!(without(true, false, source), source);
        }
    }

    #[test]
    fn a_debugger_statement_leaves_a_statement() {
        assert_eq!(
            without(
                false,
                true,
                "if (a) debugger; else b\ndebugger\nconsole.log(1)"
            ),
            "if (a) ;         else b\n;       \nconsole.log(1)"
        );
    }
}
