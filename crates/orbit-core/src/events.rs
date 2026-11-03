use crate::intent::Event;
use tokio::sync::broadcast;

/// In-process event bus on one node. The agent forwards matching events to remote
/// subscribers (`Subscribe` requests); the anchor's scheduler subscribes to every node.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(1024);
        EventBus { tx }
    }
    pub fn emit(&self, event: Event) {
        tracing::debug!(name = %event.name, "event");
        let _ = self.tx.send(event);
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}
