//! What a `require` gives, where the bundler's own helpers give something else.
//!
//! For an ES module Node gives the same object every time, and one with `__esModule` only
//! where the module has a default export. TypeScript and Babel ask for that name when they
//! compile a default import. The bundler's helper sets it on every module, and makes an
//! object for each call.
//!
//! A CommonJS file that fails is forgotten, so the next `require` of it runs it again. The
//! bundler's helper keeps what the file had exported until then and gives that.

use std::borrow::Cow;

use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_common::RUNTIME_MODULE_KEY;

const COMMONJS: &str = "export var __commonJSMin = ";

/// While the file runs, a `require` of it from a file that it loads gets what is there. The
/// error passes through a `finally`, as in Node's own loader: Node prints the line that threw,
/// and for one that a `catch` throws again that is the line of the `catch`.
const OWN_COMMONJS: &str = r#"export var __commonJSMin = (cb, mod) => () => {
  if (!mod) {
    mod = { exports: {} };
    let failed = true;
    try {
      cb(mod.exports, mod);
      failed = false;
    } finally {
      if (failed) mod = void 0;
    }
    cb = null;
  }
  return mod.exports;
};
"#;

const REQUIRED: &str = "export var __toCommonJS = ";

/// The properties are copied for each call, since an `export * from` a CommonJS file adds
/// its names only when the module has run.
const OWN_REQUIRED: &str = r#"var __required = /* @__PURE__ */ new WeakMap();
export var __toCommonJS = (mod, view) => {
  if (__hasOwnProp.call(mod, "module.exports")) return mod["module.exports"];
  if (!(view = __required.get(mod))) {
    view = {};
    if (__hasOwnProp.call(mod, "default") && !__hasOwnProp.call(mod, "__esModule"))
      __defProp(view, "__esModule", { value: true, enumerable: true });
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
        let code = with_own_helpers(args.code)
            .ok_or_else(|| anyhow::anyhow!("a helper of the bundler for `require` isn't there"))?;
        Ok(Some(HookTransformOutput {
            code: Some(code),
            map: HookTransformOutputMap::Null,
            ..Default::default()
        }))
    }
}

fn with_own_helpers(runtime: &str) -> Option<String> {
    let mut code = runtime.to_string();
    for (theirs, ours) in [(COMMONJS, OWN_COMMONJS), (REQUIRED, OWN_REQUIRED)] {
        let (before, rest) = code.split_once(theirs)?;
        let (_, after) = rest.split_once(";\n")?;
        code = format!("{before}{ours}{after}");
    }
    Some(code)
}
