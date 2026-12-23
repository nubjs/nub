use std::sync::Arc;

/// A package as a registry is asked for it: its name, and the one of the project's
/// `namedRegistries` that has to answer. The same name in two registries is two
/// packages, so whatever looks one up takes this and not a bare name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RegistryPackage {
    name: String,
    registry: Option<Arc<NamedRegistry>>,
}

/// An entry of `namedRegistries`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NamedRegistry {
    pub alias: String,
    pub url: String,
}

impl RegistryPackage {
    /// `name` in the registry that the configuration has for it.
    pub fn configured(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            registry: None,
        }
    }

    /// `name` in `registry`, whatever the configuration has for it.
    pub fn named(name: impl Into<String>, registry: Arc<NamedRegistry>) -> Self {
        Self {
            name: name.into(),
            registry: Some(registry),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn registry(&self) -> Option<&Arc<NamedRegistry>> {
        self.registry.as_ref()
    }

    /// `name@1.0.0`, or `name@work:1.0.0` for one from the named registry `work`.
    pub fn at(&self, version: &str) -> String {
        match &self.registry {
            Some(registry) => format!("{}@{}:{version}", self.name, registry.alias),
            None => format!("{}@{version}", self.name),
        }
    }
}
