//! What a `require` of an ES module gives.
//!
//! Node gives the same object every time, and one with `__esModule` only where the module has
//! a default export. TypeScript and Babel ask for that name when they compile a default
//! import. The bundler's own helper sets it on every module, and makes an object for each
//! call.

use std::borrow::Cow;

use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::RUNTIME_MODULE_KEY;

const HELPER: &str = "export var __toCommonJS = ";

/// The properties are copied for each call, since an `export * from` a CommonJS file adds
/// its names only when the module has run.
const OWN_HELPER: &str = r#"var __required = /* @__PURE__ */ new WeakMap();
export var __toCommonJS = (mod, view) => {
  if (__hasOwnProp.call(mod, "module.exports")) return mod["module.exports"];
  if (!(view = __required.get(mod))) {
    view = {};
    if (__hasOwnProp.call(mod, "default") && !__hasOwnProp.call(mod, "__esModule"))
      __defProp(view, "__esModule", { value: true });
    __required.set(mod, view);
  }
  return __copyProps(view, mod);
};
"#;

#[derive(Debug)]
pub struct RequiredModules;

impl Plugin for RequiredModules {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:required-modules")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        if args.id != RUNTIME_MODULE_KEY {
            return Ok(None);
        }
        let code = with_own_helper(args.code)
            .ok_or_else(|| anyhow::anyhow!("the bundler's helper for `require` isn't there"))?;
        Ok(Some(HookTransformOutput {
            code: Some(code),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

fn with_own_helper(runtime: &str) -> Option<String> {
    let (before, rest) = runtime.split_once(HELPER)?;
    let (_, after) = rest.split_once(";\n")?;
    Some(format!("{before}{OWN_HELPER}{after}"))
}
