//! One lock per device address, so requests to one device run in order
//! without holding up requests to other devices.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Clone, Default)]
pub(crate) struct DeviceQueues(Arc<std::sync::Mutex<HashMap<u16, Arc<Mutex<()>>>>>);

impl DeviceQueues {
    /// Waits for the turn of `addr`; the turn ends when the guard is dropped.
    pub(crate) async fn turn(&self, addr: u16) -> OwnedMutexGuard<()> {
        let queue = self.0.lock().unwrap().entry(addr).or_default().clone();
        queue.lock_owned().await
    }
}
