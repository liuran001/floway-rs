//! Tells open dashboards of new dumps. Port of `gateway/dump/src/broker.ts`
//! and `platforms/node/src/event-target-channel-broker.ts`: one process serves
//! an instance, so the channels are in memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use floway_gateway_contracts::dump::DumpMetadata;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

type Channels = HashMap<String, Vec<UnboundedSender<Arc<DumpMetadata>>>>;

/// A channel for each API key.
#[derive(Debug, Clone, Default)]
pub struct DumpBroker {
    channels: Arc<Mutex<Channels>>,
}

impl DumpBroker {
    fn channels(&self) -> MutexGuard<'_, Channels> {
        self.channels.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Everything published for the key from now on, until it is closed.
    pub fn subscribe(&self, key_id: &str) -> UnboundedReceiver<Arc<DumpMetadata>> {
        let (sender, receiver) = unbounded_channel();
        self.channels().entry(key_id.to_owned()).or_default().push(sender);
        receiver
    }

    pub fn publish(&self, key_id: &str, metadata: DumpMetadata) {
        let mut channels = self.channels();
        let Some(subscribers) = channels.get_mut(key_id) else {
            return;
        };
        let metadata = Arc::new(metadata);
        subscribers.retain(|subscriber| subscriber.send(metadata.clone()).is_ok());
        if subscribers.is_empty() {
            channels.remove(key_id);
        }
    }

    /// Ends every subscription of the key, whose dumps were turned off.
    pub fn close(&self, key_id: &str) {
        self.channels().remove(key_id);
    }
}
