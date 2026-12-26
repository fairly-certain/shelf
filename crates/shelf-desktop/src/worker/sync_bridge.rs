//! Sync node lifecycle, peer lookup, pairing decisions, and remote sync triggers.

use std::sync::Arc;

use shelf_protocol::{DeviceId, FetchState};
use shelf_sync::SyncNodeConfig;

use crate::sync_bridge::SyncBridge;

use super::{Worker, WorkerCommand, WorkerEvent};

/// Who the audit log says decided a pairing.
const PAIRING_ACTOR: &str = "person";

impl Worker {
    pub(super) fn device_name(&self, id: &DeviceId) -> Option<String> {
        let key = id.as_str().rsplit(':').next().unwrap_or_default();
        self.sync_peers
            .iter()
            .find(|p| !key.is_empty() && p.endpoint_id.starts_with(key))
            .or_else(|| self.sync_peers.first())
            .map(|p| p.name.clone())
    }

    /// The person answered a device asking to be paired.
    pub(super) fn answer_pairing(&self, endpoint_id: &str, allow: bool) {
        let clock = self.clock.as_ref();
        let answered = if allow {
            self.store.approve_peer(endpoint_id, PAIRING_ACTOR, clock)
        } else {
            self.store.reject_peer(endpoint_id, PAIRING_ACTOR, clock)
        };
        if let Err(err) = answered {
            eprintln!("shelf-desktop: could not record the pairing answer ({err})");
        }
    }

    pub(super) fn sync_soon(&self) {
        if let Some(sync) = &self.sync {
            sync.trigger_sync_now();
        }
    }

    pub(super) fn reconcile_sync(&mut self) {
        if self.sync.as_ref().is_some_and(|bridge| !bridge.is_alive()) {
            self.sync = None;
        }
        self.sync_peers = self.store.list_sync_peers(false).unwrap_or_default();
        let peers = self.sync_peers.len();
        if peers > 0 && self.sync.is_none() {
            let inbox = self.inbox.clone();
            let on_mutation = Arc::new(move || drop(inbox.send(WorkerCommand::RemoteMutated)));
            let fetched = self.out.clone();
            let fetch_inbox = self.inbox.clone();
            let on_fetch = Arc::new(move |id, state| {
                if matches!(state, FetchState::Done) {
                    drop(fetch_inbox.send(WorkerCommand::RemoteMutated));
                }
                fetched.send(WorkerEvent::FetchUpdate { id, state });
            });
            let mut cfg = SyncNodeConfig::desktop(self.data_dir.clone(), self.device_id.clone());
            cfg.on_remote_mutation = Some(on_mutation);
            match SyncBridge::start(cfg, on_fetch) {
                Ok(bridge) => self.sync = Some(bridge),
                Err(err) => eprintln!("shelf-desktop: could not start sync node ({err})"),
            }
        } else if peers == 0
            && let Some(mut bridge) = self.sync.take()
        {
            bridge.shutdown();
        }
    }
}
