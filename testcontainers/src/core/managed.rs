use std::{fmt, sync::Arc};

use tokio::sync::Mutex;

#[derive(Clone, Default)]
pub(crate) struct Managed(pub(crate) Arc<Mutex<Allocation>>);

#[derive(Default)]
pub(crate) enum Allocation {
    #[default]
    Fresh,
    #[cfg(target_os = "linux")]
    Unresolved,
    #[cfg(target_os = "linux")]
    Ready {
        // A retained handle keeps the owning helper alive even between containers.
        client: Arc<super::client::Client>,
        name: String,
        network_id: Option<String>,
    },
}

impl PartialEq for Managed {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Managed {}

impl fmt::Debug for Managed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Managed")
    }
}
