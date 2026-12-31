//! Plugin registration and metadata

/// Matter texture editor plugin
pub struct MatterPlugin {
    // Plugin state will go here
}

impl MatterPlugin {
    pub fn new() -> Self {
        Self {}
    }
}

impl Default for MatterPlugin {
    fn default() -> Self {
        Self::new()
    }
}

// For now we're not implementing the full plugin trait
// We'll first test the panel standalone
