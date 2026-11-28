//! 交易所插件注册表（`VenueRegistry`）。

use crate::plugin::{resolve_network_rest, VenueDescriptor, VenuePlugin};
use moi_core::VenueId;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
pub struct VenueRegistry {
    order: Vec<VenueId>,
    plugins: HashMap<VenueId, Arc<dyn VenuePlugin>>,
}

impl VenueRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, plugin: Arc<dyn VenuePlugin>) {
        let id = plugin.id();
        if !self.plugins.contains_key(&id) {
            self.order.push(id.clone());
        }
        self.plugins.insert(id, plugin);
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn VenuePlugin>> {
        self.plugins.get(&VenueId::new(id))
    }

    pub fn ids(&self) -> &[VenueId] {
        &self.order
    }

    pub fn all(&self) -> Vec<Arc<dyn VenuePlugin>> {
        self.order.iter().filter_map(|id| self.plugins.get(id).cloned()).collect()
    }

    pub fn descriptors(&self) -> Vec<VenueDescriptor> {
        self.order.iter().filter_map(|id| self.plugins.get(id).map(|p| p.descriptor())).collect()
    }

    pub fn resolve_rest(&self, venue_id: &str, network: &str, rest_url: Option<&str>) -> Result<String, String> {
        let plugin = self.get(venue_id).ok_or_else(|| format!("不支持的交易所「{venue_id}」"))?;
        let desc = plugin.descriptor();
        resolve_network_rest(&desc.networks, network, rest_url)
    }
}
