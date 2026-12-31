//! `module.parent` in a bundled CommonJS file.
//!
//! It is the module that first required the file, and undefined when an ES module imports
//! it: Node makes the modules an import names before it runs any of them. Code asks it
//! whether the file was started as a program: `if (!module.parent) main()`. The bundler
//! gives every file a bare `module`, on which the answer is always yes, so a library ran its
//! own command line inside the program that required it.
//!
//! Which module loads a file is known once all of them are read, and by then no hook can
//! change a module. So the file gets a [`placeholder`], and the finished chunk its answer.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, StaticMemberExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::SourceType;
use rolldown::plugin::{
    HookRenderChunkArgs, HookRenderChunkOutput, HookRenderChunkReturn, HookTransformArgs,
    HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage, Plugin,
    PluginContext, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::bundle::{
    SourceEdit, apply_source_inserts, compiles_to_commonjs, node_classifies_as_commonjs,
    splice_point,
};
use super::program_path::{Role, Roles};

/// Who loads each module.
#[derive(Debug, Default)]
pub struct Loads {
    /// The modules a `require` names.
    pub required: BTreeSet<String>,
    /// The modules an `import` statement names, and the files it is in.
    pub imported: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Debug)]
pub struct ModuleParent<R> {
    pub roles: Arc<R>,
    pub loads: Arc<Mutex<Loads>>,
    pub tsconfig: Option<PathBuf>,
    /// Each module that asks, and the number in its placeholder.
    pub asking: Mutex<BTreeMap<String, usize>>,
}

/// As long as the answer that takes its place, so that no position in the chunk moves.
fn placeholder(number: usize) -> String {
    format!("__nubRequired{number:06}")
}

impl<R: Roles + 'static> Plugin for ModuleParent<R> {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:module-parent")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform | HookUsage::RenderChunk
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let javascript = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        );
        if !javascript || self.roles.role(args.id) != Role::Module {
            return Ok(None);
        }
        let code = asks(clean_url(args.id), args.code).and_then(|at| {
            let mut asking = self.asking.lock().ok()?;
            let next = asking.len();
            let required = placeholder(*asking.entry(args.id.to_string()).or_insert(next));
            let parent = format!(
                ";module.parent = {required} \
                 ? process.mainModule ?? {{ id: __filename, filename: __filename }} : undefined;"
            );
            let insert = SourceEdit::insert(at, parent);
            Some(apply_source_inserts(args.code, vec![insert]))
        });
        Ok(code.map(|code| HookTransformOutput {
            code: Some(code),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }

    async fn render_chunk(
        &self,
        _ctx: &PluginContext,
        args: &HookRenderChunkArgs<'_>,
    ) -> HookRenderChunkReturn {
        let (Ok(asking), Ok(loads)) = (self.asking.lock(), self.loads.lock()) else {
            return Ok(None);
        };
        let mut code = Cow::Borrowed(args.code.as_str());
        for module in &args.chunk.modules.keys {
            let Some(number) = asking.get(module.as_str()) else {
                continue;
            };
            // An `import` in TypeScript that is compiled to CommonJS is a `require`.
            let required = match loads.imported.get(module.as_str()) {
                Some(files) => files
                    .iter()
                    .all(|file| compiles_to_commonjs(file, self.tsconfig.as_deref())),
                None => loads.required.contains(module.as_str()),
            };
            let placeholder = placeholder(*number);
            let answer = format!("{required:<width$}", width = placeholder.len());
            code = Cow::Owned(code.replace(&placeholder, &answer));
        }
        Ok(match code {
            Cow::Owned(code) => Some(HookRenderChunkOutput {
                code,
                map: HookTransformOutputMap::Omitted,
            }),
            Cow::Borrowed(_) => None,
        })
    }
}

/// Where the statement goes in a CommonJS file that reads its own `module.parent`.
fn asks(path: &str, source: &str) -> Option<usize> {
    if !source.contains("module") || !source.contains("parent") {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked || !node_classifies_as_commonjs(path, ModuleSyntax::of(&parsed.program)) {
        return None;
    }
    let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
    let scoping = semantic.scoping();
    if ["module", "process", "__filename"]
        .into_iter()
        .any(|name| scoping.get_root_binding(name.into()).is_some())
    {
        return None;
    }
    let mut reads = Reads {
        scoping,
        found: false,
    };
    reads.visit_program(&parsed.program);
    reads.found.then(|| splice_point(&parsed.program, source))
}

struct Reads<'s> {
    scoping: &'s Scoping,
    found: bool,
}

impl<'a> Visit<'a> for Reads<'_> {
    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        let own = |object: &Expression<'_>| {
            matches!(object, Expression::Identifier(id) if id.name == "module"
            && id.reference_id.get().is_some_and(|id| {
                self.scoping.get_reference(id).symbol_id().is_none()
            }))
        };
        self.found |= it.property.name == "parent" && own(it.object.get_inner_expression());
        walk::walk_static_member_expression(self, it);
    }
}
