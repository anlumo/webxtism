use dashmap::DashMap;

pub trait PluginVars: Send + Sync + 'static {
    fn get_var(&self, key: &str) -> Option<Vec<u8>>;
    fn set_var(&self, key: String, value: Vec<u8>);

    /// Remove a variable. Called when a guest sets a variable to "no value".
    ///
    /// The default implementation stores an empty value instead.
    fn remove_var(&self, key: &str) {
        self.set_var(key.to_owned(), Vec::new());
    }

    /// Approximate number of bytes currently stored (keys plus values).
    ///
    /// Used to enforce the manifest's `memory.max_var_bytes` (1 MiB by default)
    /// across all variables. Implementations that return `0` (the default) only
    /// get the limit enforced per variable, so they must bound their total
    /// size themselves if guests are untrusted.
    fn total_size(&self) -> usize {
        0
    }
}

/// Example implementation of the PluginVars trait.
/// It is empty by default and stores all variables in memory.
#[derive(Default, Debug)]
pub struct InMemoryVars {
    vars: DashMap<String, Vec<u8>>,
}

impl PluginVars for InMemoryVars {
    fn get_var(&self, key: &str) -> Option<Vec<u8>> {
        self.vars.get(key).map(|v| v.to_vec())
    }

    fn set_var(&self, key: String, value: Vec<u8>) {
        self.vars.insert(key, value);
    }

    fn remove_var(&self, key: &str) {
        self.vars.remove(key);
    }

    fn total_size(&self) -> usize {
        self.vars
            .iter()
            .map(|entry| entry.key().len() + entry.value().len())
            .sum()
    }
}
