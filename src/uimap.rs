//! Stand-in: the screen map is ported elsewhere, with these signatures.

use serde_json::Value;

use crate::phone::Result;

pub struct Trail;

impl Trail {
    pub fn new(_bundle_id: &str) -> Self {
        Trail
    }
    pub fn read(&mut self, _nodes: &[Value]) {}
    pub fn start_action(&mut self) {}
    pub fn touch(&mut self) {}
    pub fn append(&mut self, _nodes: &[Value]) {}
    pub fn gesture(&mut self, _action: &Value) {}
    pub fn finish(&mut self) -> Vec<Value> {
        Vec::new()
    }
}

pub fn record(_trail: &[Value], _engine: &str) {}

pub fn is_noise(label: &str) -> bool {
    label.chars().all(|c| c.is_numeric() || c.is_whitespace() || ":.,%".contains(c))
}

pub fn is_scroll_bar(label: &str) -> bool {
    regex::Regex::new(r"^(Vertical|Horizontal) scroll bar, \d+ pages?$").is_ok_and(|re| re.is_match(label))
}

pub fn main(_args: &[String]) -> Result<i32> {
    Err("the screen map is not here yet".into())
}
