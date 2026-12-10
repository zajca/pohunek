//! The live sessions of a systemd-supervised daemon, for the memory watcher.
//!
//! The worker units of the installation say which sessions have a live worker
//! and carry each worker's main process; the cgroup of that process is the
//! unit's cgroup, which is where the session's memory and swap are charged. The
//! registry names the agent profile of each session.

use pohunek_platform::process::{LinuxInspector, ProcessInspector};
use pohunek_platform::supervisor::systemd::SystemdSupervisor;
use pohunek_platform::supervisor::{MemoryLimits, WorkerKey};
use protocol::SessionId;
use tracing::{debug, info, warn};

use crate::memory_watch::{LiveSession, LiveSessionSource, LiveSessionsFuture};
use crate::session::SessionRegistry;

// Rust guideline compliant 2026-12-10

/// Makes the sessions slice carry `limits` and logs what was applied and what
/// was held back because the live sessions use more than the bound allows.
///
/// # Errors
///
/// Returns the platform error when the manager is unreachable or rejects the
/// properties.
pub async fn reconcile_slice_memory(
    supervisor: &SystemdSupervisor,
    limits: MemoryLimits,
) -> Result<(), pohunek_platform::supervisor::Error> {
    let outcome = supervisor.reconcile_slice_memory(limits).await?;
    if outcome.changed {
        info!(
            memory.high = ?limits.high,
            memory.max = ?limits.max,
            memory.swap_max = ?limits.swap_max,
            "applied the sessions slice memory bounds"
        );
    }
    if !outcome.held_back.is_empty() {
        warn!(
            held_back = ?outcome.held_back,
            "sessions slice memory bounds below the live sessions' usage were not applied; \
             restart the daemon once they use less"
        );
    }
    Ok(())
}

/// Live sessions found through the systemd user manager and the registry.
#[derive(Debug, Clone)]
pub struct SystemdLiveSessions {
    supervisor: SystemdSupervisor,
    sessions: SessionRegistry,
}

impl SystemdLiveSessions {
    /// A source over `supervisor`'s worker units and `sessions`' agent names.
    #[must_use]
    pub fn new(supervisor: SystemdSupervisor, sessions: SessionRegistry) -> Self {
        Self {
            supervisor,
            sessions,
        }
    }
}

impl LiveSessionSource for SystemdLiveSessions {
    fn live_sessions(&self) -> LiveSessionsFuture<'_> {
        Box::pin(async move {
            let discovery = match self.supervisor.discover_units().await {
                Ok(discovery) => discovery,
                Err(error) => {
                    debug!(%error, "the worker units could not be listed for the memory watcher");
                    return Vec::new();
                }
            };
            let agents: std::collections::HashMap<String, String> = self
                .sessions
                .list_raw()
                .await
                .into_iter()
                .map(|info| (info.id.0, info.agent))
                .collect();
            let inspector = LinuxInspector::new();
            let mut live = Vec::new();
            for observation in discovery.observations {
                let (Some(process), Ok(key)) = (
                    observation.process,
                    WorkerKey::from_service_id(&observation.id),
                ) else {
                    continue;
                };
                let control_group = match inspector.control_group(process.pid) {
                    Ok(Some(group)) => group,
                    Ok(None) => continue,
                    Err(error) => {
                        debug!(%error, "a worker's cgroup could not be read");
                        continue;
                    }
                };
                let session_id = key.session_id().to_owned();
                let agent = agents.get(&session_id).cloned().unwrap_or_default();
                live.push(LiveSession {
                    id: SessionId(session_id),
                    agent,
                    control_group,
                });
            }
            live
        })
    }
}
