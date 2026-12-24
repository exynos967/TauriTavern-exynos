use tt_adapter_quickjs::rquickjs::loader::{ImportAttributes, Loader, Resolver};
use tt_adapter_quickjs::rquickjs::{Ctx, Error, Module, Result};

use super::files::{Files, resolve_path};
use super::runtime::RUNTIME_MODULE;

pub(super) struct ModuleResolver;

impl Resolver for ModuleResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> Result<String> {
        if attributes.is_some() {
            return Err(Error::new_resolving_message(
                base,
                name,
                "Import attributes are not supported; import a .js/.mjs module.",
            ));
        }
        if name == RUNTIME_MODULE
            || crate::kit::MODULES
                .iter()
                .any(|(module, _)| *module == name)
        {
            return Ok(name.to_owned());
        }
        if !name.starts_with(['/', '.']) {
            return Err(Error::new_resolving_message(
                base,
                name,
                "This module is not available. Import a workspace .js/.mjs file or a built-in module listed in js --help.",
            ));
        }
        let directory = base
            .rsplit_once('/')
            .map_or("/", |(directory, _)| directory);
        let path = resolve_path(directory, name)
            .map_err(|message| Error::new_resolving_message(base, name, message))?;
        ensure_module_path(&path)
            .map_err(|message| Error::new_resolving_message(base, name, message))?;
        Ok(path)
    }
}

pub(super) struct ModuleLoader(pub Files);

impl Loader for ModuleLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> Result<Module<'js>> {
        if let Some((_, source)) = crate::kit::MODULES
            .iter()
            .find(|(module, _)| *module == name)
        {
            self.0
                .charge_input(source.len())
                .map_err(|message| Error::new_loading_message(name, message))?;
            return Module::declare(ctx.clone(), name, *source);
        }
        let source = self
            .0
            .read(name)
            .map_err(|message| Error::new_loading_message(name, message))?;
        Module::declare(ctx.clone(), name, source)
    }
}

pub(super) fn ensure_module_path(path: &str) -> std::result::Result<(), String> {
    if path.ends_with(".js") || path.ends_with(".mjs") {
        Ok(())
    } else {
        Err(format!(
            "`{path}` must be an explicit .js or .mjs module path."
        ))
    }
}

#[cfg(test)]
mod tests {
    use tt_adapter_quickjs::rquickjs::loader::Loader;
    use tt_adapter_quickjs::{QuickJsSandbox, SandboxInterrupt, SandboxLimits, format_exception};

    use super::*;

    struct RejectAllLoader;

    impl Loader for RejectAllLoader {
        fn load<'js>(
            &mut self,
            _ctx: &Ctx<'js>,
            name: &str,
            _attributes: Option<ImportAttributes<'js>>,
        ) -> Result<Module<'js>> {
            Err(Error::new_loading_message(name, "loader should not run"))
        }
    }

    #[test]
    fn resolver_rejects_bare_specifiers_remote_urls_invalid_extensions_and_drive_letters() {
        let sandbox = QuickJsSandbox::new(SandboxLimits::default(), SandboxInterrupt::new())
            .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");

        context.with(|ctx| {
            let mut resolver = ModuleResolver;

            // Valid built-in and workspace .js/.mjs modules resolve cleanly.
            assert_eq!(
                resolver
                    .resolve(&ctx, "/scratch/main.js", RUNTIME_MODULE, None)
                    .unwrap(),
                RUNTIME_MODULE
            );
            assert_eq!(
                resolver
                    .resolve(&ctx, "/scratch/main.js", "@tauritavern/kit/dayjs", None)
                    .unwrap(),
                "@tauritavern/kit/dayjs"
            );
            assert_eq!(
                resolver
                    .resolve(&ctx, "/scratch/main.js", "./helper.js", None)
                    .unwrap(),
                "/scratch/helper.js"
            );
            assert_eq!(
                resolver
                    .resolve(&ctx, "/scratch/sub/main.js", "../lib/util.mjs", None)
                    .unwrap(),
                "/scratch/lib/util.mjs"
            );
            assert_eq!(
                resolver
                    .resolve(&ctx, "/output/main.js", "/scratch/abs.js", None)
                    .unwrap(),
                "/scratch/abs.js"
            );

            // Bare specifiers and remote URLs are rejected.
            for specifier in [
                "fs",
                "node:fs",
                "lodash",
                "https://evil.example/mod.js",
                "http://127.0.0.1/mod.js",
                "file:///etc/passwd",
                "data:text/javascript,export default 1",
            ] {
                let err = resolver
                    .resolve(&ctx, "/scratch/main.js", specifier, None)
                    .expect_err(specifier);
                let msg = err.to_string();
                assert!(
                    msg.contains("This module is not available"),
                    "specifier={specifier}, err={msg}"
                );
            }

            // Non-.js/.mjs extensions are rejected.
            for specifier in [
                "./script.ts",
                "./data.json",
                "/scratch/readme.txt",
                "./noext",
                "/scratch/legacy.cjs",
            ] {
                let err = resolver
                    .resolve(&ctx, "/scratch/main.js", specifier, None)
                    .expect_err(specifier);
                let msg = err.to_string();
                assert!(
                    msg.contains("must be an explicit .js or .mjs module path"),
                    "specifier={specifier}, err={msg}"
                );
            }

            // Drive-letter, backslash, and NUL paths are rejected.
            for specifier in [
                "C:/Windows/mod.js",
                "C:\\Windows\\mod.js",
                "/C:/Windows/mod.js",
                "./../C:/Windows/mod.js",
                "./a\\b.js",
                "/scratch/a\0b.js",
            ] {
                assert!(
                    resolver
                        .resolve(&ctx, "/scratch/main.js", specifier, None)
                        .is_err(),
                    "specifier `{specifier}` must be rejected"
                );
            }
        });
    }

    #[test]
    fn resolver_rejects_import_attributes_during_module_evaluation() {
        for source in [
            "import data from './data.js' with { type: 'json' }; console.log(data);",
            "import rt from '@tauritavern/runtime' with { type: 'json' }; console.log(rt);",
        ] {
            let sandbox = QuickJsSandbox::new(SandboxLimits::default(), SandboxInterrupt::new())
                .expect("sandbox");
            sandbox
                .runtime()
                .set_loader(ModuleResolver, RejectAllLoader);
            let context = sandbox.new_full_context().expect("context");

            let message = context.with(|ctx| {
                let err = Module::declare(ctx.clone(), "/scratch/entry.js", source)
                    .and_then(|module| module.eval().map(|(_, promise)| promise))
                    .and_then(|promise| promise.finish::<tt_adapter_quickjs::rquickjs::Value>())
                    .expect_err("import attributes must be rejected");
                format_exception(&ctx, &err)
            });
            assert!(
                message.contains("Import attributes are not supported"),
                "source={source}, message={message}"
            );
        }
    }
}
