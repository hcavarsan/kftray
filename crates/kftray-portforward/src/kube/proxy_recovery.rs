use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use futures::StreamExt;
use kftray_commons::models::config_model::Config;
use kftray_commons::utils::db_mode::DatabaseMode;
use kube_runtime::WatchStreamExt;
use once_cell::sync::Lazy;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

// ============================================================================
// T2: Recovery Constants and Enums
// ============================================================================

/// Maximum number of recovery attempts before giving up
pub const MAX_RECOVERY_ATTEMPTS: u32 = 5;

/// Base backoff duration in seconds (exponential backoff: 2, 4, 8, 16, 32)
pub const BASE_BACKOFF_SECS: u64 = 2;

/// Maximum backoff duration in seconds (caps exponential growth)
pub const MAX_BACKOFF_SECS: u64 = 32;

/// Timeout for waiting for a pod to become ready during recovery, matching
/// the initial deploy wait (`wait_for_relay_pod`/`wait_for_relay_startup` in
/// `kube::proxy`): the startup probe alone can take ~30s, so a shorter
/// recovery wait gives up before a healthy relay would have reported ready.
pub const POD_READY_TIMEOUT_SECS: u64 = 120;

/// Represents the current state of a proxy recovery operation
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryState {
    /// No recovery in progress
    Idle,
    /// Actively monitoring pod health
    Monitoring,
    /// Retrying after failure
    Retrying {
        /// Current attempt number (1-indexed)
        attempt: u32,
        /// Error message from last failure
        last_error: String,
    },
    /// Recovery failed after all attempts exhausted
    Failed {
        /// Total number of attempts made
        total_attempts: u32,
        /// Final error message
        final_error: String,
    },
    /// Recovery was cancelled by user or system
    Cancelled,
}

/// Type of proxy workload being recovered
#[derive(Debug, Clone, PartialEq)]
pub enum ProxyType {
    /// Direct pod forwarding (bare pod)
    BarePod,
    /// Deployment-based forwarding
    Deployment,
}

/// Signal that triggers recovery logic
#[derive(Debug, Clone, PartialEq)]
pub enum RecoverySignal {
    /// Pod was terminated or deleted
    PodDied,
    /// Network stream failed
    StreamFailed,
    /// Health check detected unhealthy state
    HealthCheckFailed,
    /// The pod a pod-targeted relay dials is gone and a ready replacement
    /// exists; the relay has to be re-deployed against the new address.
    TargetChanged,
}

pub(crate) struct PendingSignals {
    rx: tokio::sync::broadcast::Receiver<RecoverySignal>,
    target_changed: bool,
}

impl PendingSignals {
    fn new(rx: tokio::sync::broadcast::Receiver<RecoverySignal>) -> Self {
        Self {
            rx,
            target_changed: false,
        }
    }

    async fn recv(&mut self) -> Result<RecoverySignal, tokio::sync::broadcast::error::RecvError> {
        if std::mem::take(&mut self.target_changed) {
            return Ok(RecoverySignal::TargetChanged);
        }
        self.rx.recv().await
    }

    /// Called once the forward being recovered can no longer send: what it
    /// queued describes the outage this round repairs, and would start another
    /// round after it succeeds. A destination change is kept unless
    /// `redeploying`, since only a new relay resolves its destination again.
    fn discard_stale(&mut self, redeploying: bool) {
        use tokio::sync::broadcast::error::TryRecvError;
        loop {
            match self.rx.try_recv() {
                Ok(RecoverySignal::TargetChanged) => self.target_changed = true,
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if redeploying {
            self.target_changed = false;
        }
    }
}

// ============================================================================
// T3: Per-Config Recovery Coordinator
// ============================================================================

/// Global per-config-id recovery lock
///
/// Prevents race conditions between pod watcher and network monitor.
/// Each config_id gets its own Mutex to serialize recovery attempts.
pub static RECOVERY_LOCKS: Lazy<DashMap<i64, Arc<Mutex<()>>>> = Lazy::new(DashMap::new);

/// Global map of active recovery managers, keyed by config_id.
/// Used to cancel recovery when user stops a port forward.
pub static RECOVERY_MANAGERS: Lazy<DashMap<i64, Arc<ProxyRecoveryManager>>> =
    Lazy::new(DashMap::new);

/// Spawn a recovery manager for the given config and proxy type.
///
/// This is a **sync** helper to avoid opaque-type cycles when called from
/// async proxy functions that are themselves awaited by
/// `deploy_and_forward_pod`.
pub fn spawn_recovery_manager(
    config: Config, proxy_type: ProxyType, mode: DatabaseMode, ssl_override: bool,
    destination: String,
) {
    let Some(config_id) = config.id else {
        return;
    };

    let mut spawned = false;
    RECOVERY_MANAGERS.entry(config_id).or_insert_with(|| {
        let manager = Arc::new(ProxyRecoveryManager::new(
            config,
            proxy_type,
            mode,
            ssl_override,
            destination,
        ));
        let rx = manager.recovery_signal_tx.subscribe();
        let manager_for_task = Arc::clone(&manager);
        tokio::spawn(async move {
            manager_for_task.run_recovery_loop_with_rx(rx).await;
        });
        if manager.config.workload_type.as_deref() == Some("pod") {
            let manager_for_watch = Arc::clone(&manager);
            tokio::spawn(async move {
                watch_relay_target(manager_for_watch).await;
            });
        }
        spawned = true;
        manager
    });

    if spawned {
        log::info!("Spawned recovery manager for proxy config {}", config_id);
    } else {
        log::debug!("Recovery manager already active for config {}", config_id);
    }
}

/// Acquire (or create) the recovery lock for a config_id
///
/// This serializes start, stop, and recovery operations for each config.
/// Multiple callers will block until the lock is released.
///
/// # Arguments
/// * `config_id` - The configuration ID to lock
///
/// # Returns
/// An Arc<Mutex<()>> that can be locked to serialize config lifecycle operations
pub async fn acquire_recovery_lock(config_id: i64) -> Arc<Mutex<()>> {
    RECOVERY_LOCKS
        .entry(config_id)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Remove an unused recovery lock for a config_id
///
/// Call this during cleanup (e.g., when stopping a port forward) to free
/// resources. Locks that are still held or awaited remain registered.
///
/// # Arguments
/// * `config_id` - The configuration ID whose lock should be removed
pub fn remove_recovery_lock(config_id: i64) {
    RECOVERY_LOCKS.remove_if(&config_id, |_, lock| Arc::strong_count(lock) == 1);
}

/// Whether config_id's recovery manager is actively retrying right now.
///
/// `RECOVERY_LOCKS` is taken by start, stop, and delete as well as recovery,
/// so its presence no longer means "recovery in progress". `RECOVERY_MANAGERS`
/// holds an entry for a proxy forward's whole lifetime, most of which is
/// spent `Idle` or `Monitoring`; only `Retrying` is an active recovery
/// attempt that a caller such as the network monitor should not race.
pub fn recovery_in_progress(config_id: i64) -> bool {
    let Some(manager) = RECOVERY_MANAGERS.get(&config_id) else {
        return false;
    };
    match manager.state.try_read() {
        Ok(state) => matches!(*state, RecoveryState::Retrying { .. }),
        // A concurrent state transition is itself part of an active
        // recovery attempt, so treat contention as in-progress.
        Err(_) => true,
    }
}

// ============================================================================
// T6: Proxy Recovery Manager
// ============================================================================

/// Manages proxy pod recovery with exponential backoff.
///
/// Listens for [`RecoverySignal`]s and performs up to [`MAX_RECOVERY_ATTEMPTS`]
/// retries with exponential backoff. Updates [`ConfigState`] in the database
/// so the UI can display recovery progress.
pub struct ProxyRecoveryManager {
    /// Port-forward configuration being recovered
    pub config: Config,
    /// Extracted config ID for convenience
    pub config_id: i64,
    /// Type of proxy workload (bare pod vs deployment)
    pub proxy_type: ProxyType,
    /// Token to cancel the recovery loop
    cancel_token: CancellationToken,
    /// Current recovery state (async-safe)
    state: Arc<tokio::sync::RwLock<RecoveryState>>,
    /// Broadcast sender to trigger recovery from any source
    recovery_signal_tx: tokio::sync::broadcast::Sender<RecoverySignal>,
    mode: DatabaseMode,
    ssl_override: bool,
    /// The API server the relay was created on. The context named by the
    /// configuration can come to mean another server while the forward runs;
    /// recovery must not delete and redeploy there and leave this one's relay
    /// behind.
    destination: String,
}

impl ProxyRecoveryManager {
    /// Create a new recovery manager for the given config and proxy type.
    ///
    /// # Arguments
    /// * `config` - The port-forward configuration to recover
    /// * `proxy_type` - Whether this is a bare pod or deployment proxy
    pub fn new(
        config: Config, proxy_type: ProxyType, mode: DatabaseMode, ssl_override: bool,
        destination: String,
    ) -> Self {
        let config_id = config.id.unwrap_or(0);
        let (recovery_signal_tx, _) = tokio::sync::broadcast::channel::<RecoverySignal>(16);
        Self {
            config,
            config_id,
            proxy_type,
            cancel_token: CancellationToken::new(),
            state: Arc::new(tokio::sync::RwLock::new(RecoveryState::Idle)),
            recovery_signal_tx,
            mode,
            ssl_override,
            destination,
        }
    }

    /// Send a recovery signal to trigger the recovery loop.
    ///
    /// Safe to call from any context. If the loop is not running or
    /// the receiver has been dropped, the signal is silently discarded.
    pub fn signal_recovery(&self, signal: RecoverySignal) {
        let _ = self.recovery_signal_tx.send(signal);
    }

    #[cfg(test)]
    pub(crate) fn subscribe_recovery_signals(
        &self,
    ) -> tokio::sync::broadcast::Receiver<RecoverySignal> {
        self.recovery_signal_tx.subscribe()
    }

    /// Cancel the recovery loop.
    ///
    /// The loop will exit at the next cancellation check point.
    pub fn cancel(&self) {
        self.cancel_token.cancel();
    }

    /// Main recovery loop — subscribe to signals, retry with backoff.
    ///
    /// Runs until cancelled via [`cancel()`](Self::cancel), or until every
    /// attempt for a signal fails, which stops the forward. On each signal:
    /// 1. Acquires the per-config recovery lock
    /// 2. Retries up to [`MAX_RECOVERY_ATTEMPTS`] times with exponential backoff
    /// 3. Updates [`ConfigState`] in the database at each step
    pub async fn run_recovery_loop(&self) {
        let rx = self.recovery_signal_tx.subscribe();
        self.run_recovery_loop_with_rx(rx).await;
    }

    pub async fn run_recovery_loop_with_rx(
        &self, rx: tokio::sync::broadcast::Receiver<RecoverySignal>,
    ) {
        let mut signals = PendingSignals::new(rx);
        {
            let mut s = self.state.write().await;
            *s = RecoveryState::Monitoring;
        }

        loop {
            // Wait for a signal or cancellation
            let signal = tokio::select! {
                result = signals.recv() => {
                    match result {
                        Ok(sig) => sig,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("Recovery signal receiver lagged by {} messages for config {}", n, self.config_id);
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            log::debug!("Recovery signal channel closed for config {}", self.config_id);
                            return;
                        }
                    }
                }
                _ = self.cancel_token.cancelled() => {
                    let mut s = self.state.write().await;
                    *s = RecoveryState::Cancelled;
                    log::debug!("Recovery loop cancelled for config {}", self.config_id);
                    return;
                }
            };

            log::info!(
                "Recovery signal {:?} received for config {}",
                signal,
                self.config_id
            );

            // Acquire the per-config lock to serialize recovery attempts
            let lock = acquire_recovery_lock(self.config_id).await;
            let _guard = lock.lock().await;

            let mut all_attempts_exhausted = true;
            for attempt in 1..=MAX_RECOVERY_ATTEMPTS {
                if self.cancel_token.is_cancelled() {
                    all_attempts_exhausted = false;
                    break;
                }

                // Calculate exponential backoff: 2^(attempt-1) * BASE, capped at MAX
                let backoff = std::cmp::min(
                    BASE_BACKOFF_SECS.saturating_mul(1u64 << (attempt - 1)),
                    MAX_BACKOFF_SECS,
                );

                {
                    let mut s = self.state.write().await;
                    *s = RecoveryState::Retrying {
                        attempt,
                        last_error: "Attempting recovery".to_string(),
                    };
                }

                self.update_config_state_fields(true, true, Some(attempt as i32), None)
                    .await;

                log::info!(
                    "Recovery attempt {}/{} for config {} (backoff {}s)",
                    attempt,
                    MAX_RECOVERY_ATTEMPTS,
                    self.config_id,
                    backoff
                );

                // Sleep with cancellation awareness
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    _ = self.cancel_token.cancelled() => {
                        all_attempts_exhausted = false;
                        break;
                    }
                }

                let result = tokio::select! {
                    biased;
                    _ = self.cancel_token.cancelled() => {
                        all_attempts_exhausted = false;
                        break;
                    }
                    result = kftray_telemetry::measure(
                        kftray_telemetry::Operation::Recover,
                        self.do_recovery_attempt(&signal, &mut signals),
                    ) => result,
                };
                match result {
                    Ok(()) => {
                        log::info!(
                            "Recovery succeeded for config {} on attempt {}",
                            self.config_id,
                            attempt
                        );
                        {
                            let mut s = self.state.write().await;
                            *s = RecoveryState::Monitoring;
                        }
                        self.update_config_state_fields(true, false, None, None)
                            .await;
                        all_attempts_exhausted = false;
                        break;
                    }
                    Err(e) => {
                        log::error!(
                            "Recovery attempt {}/{} failed for config {}: {}",
                            attempt,
                            MAX_RECOVERY_ATTEMPTS,
                            self.config_id,
                            e
                        );
                        self.update_config_state_fields(
                            true,
                            true,
                            Some(attempt as i32),
                            Some(e.to_string()),
                        )
                        .await;
                    }
                }
            }

            // All attempts exhausted without success or cancellation
            if all_attempts_exhausted {
                let final_error = format!(
                    "Recovery failed after {} attempts for config {}",
                    MAX_RECOVERY_ATTEMPTS, self.config_id
                );
                log::error!("{}", final_error);
                {
                    let mut s = self.state.write().await;
                    *s = RecoveryState::Failed {
                        total_attempts: MAX_RECOVERY_ATTEMPTS,
                        final_error: final_error.clone(),
                    };
                }
                drop(_guard);
                drop(lock);
                remove_recovery_lock(self.config_id);
                // The process and its listener are still registered. Without a
                // stop the row shows stopped while its port stays bound, and the
                // next start is refused as already running. The stop takes the
                // recovery lock, so it runs only after the guard is released. A
                // stop that returns before removing the process, as when another
                // instance holds the config lock, is retried for the same reason.
                loop {
                    let stopped = crate::kube::stop::stop_port_forward_with_mode(
                        self.config_id.to_string(),
                        self.mode,
                    )
                    .await;
                    if !crate::port_forward::CHILD_PROCESSES.contains_key(&self.config_id) {
                        if let Err(e) = stopped {
                            log::warn!(
                                "Stopping config {} after failed recovery: {e}",
                                self.config_id
                            );
                        }
                        break;
                    }
                    // A stop or start elsewhere has taken this id over since.
                    if !RECOVERY_MANAGERS
                        .get(&self.config_id)
                        .is_some_and(|manager| std::ptr::eq(manager.as_ref(), self))
                    {
                        return;
                    }
                    let error = format!(
                        "Could not stop config {} after failed recovery: {}",
                        self.config_id,
                        stopped.err().unwrap_or_default()
                    );
                    log::warn!("{error}");
                    self.update_config_state_fields(true, false, None, Some(error))
                        .await;
                    tokio::time::sleep(Duration::from_secs(MAX_BACKOFF_SECS)).await;
                }
                self.update_config_state_fields(false, false, None, Some(final_error))
                    .await;
                self.cancel();
                RECOVERY_MANAGERS.remove_if(&self.config_id, |_, manager| {
                    std::ptr::eq(manager.as_ref(), self)
                });
                return;
            }
            drop(_guard);
            drop(lock);
            remove_recovery_lock(self.config_id);
            // Lock released when _guard drops
        }
    }

    /// Attempt a single recovery operation.
    ///
    /// Dispatches on the signal and [`ProxyType`]:
    /// - [`RecoverySignal::TargetChanged`] → full re-deployment via [`recover_bare_pod()`],
    ///   whatever the proxy type: the relay's destination is baked into its manifest, so a new
    ///   address needs a new relay
    /// - [`ProxyType::BarePod`] → full re-deployment via [`recover_bare_pod()`]
    /// - [`ProxyType::Deployment`] → stream reconnection via [`recover_deployment()`]
    async fn do_recovery_attempt(
        &self, signal: &RecoverySignal, signals: &mut PendingSignals,
    ) -> anyhow::Result<()> {
        // Under the same cross-process lock as a start, stop or delete, and
        // against the row as it is now: another instance can have stopped or
        // deleted this configuration since the last attempt, and recovering
        // it would recreate a relay nothing tracks.
        let _shared = kftray_commons::utils::config_dir::lock_config(
            self.config_id,
            self.mode,
            crate::kube::stop::SHARED_LOCK_WAIT,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        if kftray_commons::utils::config::get_config_with_mode(self.config_id, self.mode)
            .await
            .is_err()
        {
            anyhow::bail!(
                "Config {} no longer exists; not recovering it",
                self.config_id
            );
        }
        if let Some(owner) =
            crate::kube::stop::running_in_another_process(self.config_id, self.mode).await
        {
            anyhow::bail!(
                "Config {} is being forwarded by another kftray process ({owner}); not recovering \
                 it here",
                self.config_id
            );
        }
        let client_key = crate::kube::shared_client::ServiceClientKey::new(
            self.config.context.clone(),
            self.config.kubeconfig.clone(),
        );
        let connection = crate::kube::shared_client::SHARED_CLIENT_MANAGER
            .get_connection(client_key)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get K8s client: {}", e))?;
        // Checked before anything is listed, deleted or redeployed: the stop
        // path refuses to clean up on a server other than the one the relay
        // was created on, and recovery would otherwise delete a matching
        // relay there and move the forward with the original still running.
        let resolved = crate::kube::client::cluster_identity(&connection.cluster_url);
        if resolved != self.destination {
            anyhow::bail!(
                "Context {} now resolves to {resolved} rather than {}; not recovering config {} \
                 against a different server",
                self.config.context.as_deref().unwrap_or_default(),
                self.destination,
                self.config_id
            );
        }
        let client = connection.client.clone();

        if *signal == RecoverySignal::TargetChanged || self.proxy_type == ProxyType::BarePod {
            recover_bare_pod(
                &self.config,
                &client,
                self.mode,
                self.ssl_override,
                &self.cancel_token,
                &self.destination,
                signals,
            )
            .await
        } else {
            recover_deployment(
                &self.config,
                &client,
                self.mode,
                self.ssl_override,
                &self.cancel_token,
                &self.destination,
                signals,
            )
            .await
        }
    }

    /// Update ConfigState fields in the database for UI display.
    async fn update_config_state_fields(
        &self, is_running: bool, is_retrying: bool, retry_count: Option<i32>,
        last_error: Option<String>,
    ) {
        let state = kftray_commons::models::config_state_model::ConfigState {
            id: None,
            config_id: self.config_id,
            is_running,
            process_id: if is_running {
                Some(std::process::id())
            } else {
                None
            },
            is_retrying,
            retry_count,
            last_error,
            process_start: None,
        };
        if let Err(e) =
            kftray_commons::utils::config_state::update_config_state_with_mode(&state, self.mode)
                .await
        {
            log::error!(
                "Failed to update ConfigState for config {}: {}",
                self.config_id,
                e
            );
        }
    }
}

// ============================================================================
// T7: Bare Pod Recovery
// ============================================================================

/// Stops the registered forward before a re-deployment binds its local port
/// again. A listener that outlasted the shutdown bound would still hold that
/// port, so the attempt fails here, clearly and before a new relay is created
/// for it; the next attempt finds the registry empty and meets the free-port
/// check, by which time the listener has usually returned.
async fn cleanup_child_processes_for_config(config_id: i64) -> anyhow::Result<()> {
    if let Some((_, mut process)) = crate::port_forward::CHILD_PROCESSES.remove(&config_id) {
        process.cleanup_and_abort().await.map_err(|held| {
            anyhow::anyhow!("Re-deployment of config {config_id} stopped: {held}")
        })?;
    }
    Ok(())
}

/// Recover a bare pod proxy by fully re-deploying.
///
/// Bare pods have no controller (no Deployment/ReplicaSet), so when the pod
/// dies there is nothing to auto-restart it. This function:
/// 1. Cleans up old cluster resources (pods, deployments) to prevent orphans
/// 2. Removes stale [`CHILD_PROCESSES`](crate::port_forward::CHILD_PROCESSES) entries for this
///    config
/// 3. Re-deploys a fresh proxy pod via
///    [`deploy_and_forward_pod()`](crate::kube::proxy::deploy_and_forward_pod)
pub(crate) async fn recover_bare_pod(
    config: &Config, client: &kube::Client, mode: DatabaseMode, ssl_override: bool,
    cancellation: &CancellationToken, destination: &str, signals: &mut PendingSignals,
) -> anyhow::Result<()> {
    let config_id = config
        .id
        .ok_or_else(|| anyhow::anyhow!("Config has no ID"))?;
    let namespace = &config.namespace;

    crate::kube::stop::delete_proxy_cluster_resources(client.clone(), namespace, config_id, mode)
        .await
        .map_err(anyhow::Error::msg)?;
    cleanup_child_processes_for_config(config_id).await?;
    signals.discard_stale(true);

    // Registered in STARTING_PROXIES for the whole redeploy: between the
    // CHILD_PROCESSES cleanup above and the fresh entry `start_proxy_config`
    // inserts, nothing else marks this config active, and an idle-delete
    // running in that window would remove a row recovery is about to
    // recreate a relay for. This also keeps a concurrent manual start from
    // racing a second relay into existence for the same config.
    let (mut queued, mut rejected) = crate::kube::proxy::register_start_batch(vec![config.clone()]);
    let Some((_, startup)) = queued.pop() else {
        let error = rejected
            .pop()
            .map(|(_, error)| error)
            .unwrap_or_else(|| "Failed to register recovery startup".to_string());
        return Err(anyhow::anyhow!("Re-deployment failed: {error}"));
    };

    // Re-run the same duplicate / already-running / other-process /
    // existence checks a normal start goes through: recovery re-enters the
    // start path outside `process_single_proxy_config` and would otherwise
    // recreate a relay for a config another process, or another start,
    // already owns.
    if let Err(error) = crate::kube::proxy::verify_start_preconditions(config_id, mode).await {
        drop(startup);
        return Err(anyhow::anyhow!("Re-deployment refused: {error}"));
    }

    // Step 3: Re-deploy via the existing deploy_and_forward_pod() function
    // This generates a new hashed_name and creates a fresh pod + port forward
    //
    // Also races the freshly registered PendingStart's own cancellation:
    // stop-all and a per-config stop cancel every `STARTING_PROXIES` entry,
    // and this redeploy must abort on that signal even if it ever runs
    // without the recovery manager's own token also firing.
    let result = tokio::select! {
        biased;
        _ = startup.cancellation().cancelled() => {
            Err(format!("Re-deployment cancelled for config {config_id}"))
        }
        result = crate::kube::proxy::start_proxy_config(
            config.clone(),
            mode,
            ssl_override,
            cancellation,
            Some(destination),
        ) => result,
    };
    drop(startup);
    result
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("Re-deployment failed: {}", e))
}

// ============================================================================
// T8: Deployment Recovery
// ============================================================================

/// The relay Deployment the registered forward for `config_id` selects pods
/// by, as recorded when it started.
///
/// The recovery manager's own copy of the configuration goes stale after a
/// re-deployment: the manager outlives it, and the fresh start registers a
/// new process rather than replacing the manager.
fn active_relay_name(config_id: i64) -> Option<String> {
    crate::port_forward::CHILD_PROCESSES
        .get(&config_id)
        .and_then(|process| process.config().and_then(|config| config.service.clone()))
}

/// The address the registered forward's relay was deployed to dial, as
/// resolved when it started. Read from the registered process for the same
/// reason as [`active_relay_name`].
fn active_relay_target(config_id: i64) -> Option<String> {
    crate::port_forward::CHILD_PROCESSES
        .get(&config_id)
        .and_then(|process| {
            process
                .config()
                .and_then(|config| config.remote_address.clone())
        })
}

/// Follows the pods behind a pod-targeted relay and asks for a re-deployment
/// once the pod the running relay dials is no longer ready while another one
/// is. A rollout replaces the pod and its IP, and the relay's destination is
/// fixed in its manifest, so without this the forward would keep sending to
/// an address nothing listens on.
///
/// Each stale address is reported once: the redeploy takes a few seconds, and
/// the events that keep arriving meanwhile describe the same change. A
/// replacement that is not ready yet is waited for rather than reported, so a
/// rollout that briefly has no ready pod does not spend recovery attempts on
/// a relay with nowhere to send.
async fn watch_relay_target(manager: Arc<ProxyRecoveryManager>) {
    let Some(selector) = manager
        .config
        .target
        .clone()
        .filter(|selector| !selector.trim().is_empty())
    else {
        return;
    };
    let config_id = manager.config_id;
    let key = crate::kube::shared_client::ServiceClientKey::new(
        manager.config.context.clone(),
        manager.config.kubeconfig.clone(),
    );
    let connection = match crate::kube::shared_client::SHARED_CLIENT_MANAGER
        .get_connection(key)
        .await
    {
        Ok(connection) => connection,
        Err(error) => {
            log::warn!("Not watching the relay target for config {config_id}: {error}");
            return;
        }
    };
    let pods: kube::Api<k8s_openapi::api::core::v1::Pod> =
        kube::Api::namespaced(connection.client.clone(), &manager.config.namespace);
    let watcher = kube_runtime::watcher(
        pods,
        kube_runtime::watcher::Config::default().labels(&selector),
    )
    .default_backoff();
    futures::pin_mut!(watcher);

    let mut known: std::collections::HashMap<String, k8s_openapi::api::core::v1::Pod> =
        std::collections::HashMap::new();
    let mut listed = false;
    let mut reported: Option<String> = None;
    loop {
        let event = tokio::select! {
            biased;
            _ = manager.cancel_token.cancelled() => return,
            event = watcher.next() => match event {
                Some(Ok(event)) => event,
                Some(Err(error)) => {
                    log::debug!("Retrying the relay target watch for config {config_id}: {error}");
                    continue;
                }
                None => return,
            },
        };
        match event {
            kube_runtime::watcher::Event::Init => {
                known.clear();
                listed = false;
            }
            kube_runtime::watcher::Event::InitDone => listed = true,
            kube_runtime::watcher::Event::InitApply(pod)
            | kube_runtime::watcher::Event::Apply(pod) => {
                if let Some(name) = pod.metadata.name.clone() {
                    known.insert(name, pod);
                }
            }
            kube_runtime::watcher::Event::Delete(pod) => {
                if let Some(name) = pod.metadata.name.as_deref() {
                    known.remove(name);
                }
            }
        }
        if !listed {
            continue;
        }
        let Some(current) = active_relay_target(config_id) else {
            continue;
        };
        if known
            .values()
            .any(|pod| crate::kube::proxy::ready_pod_ip(pod) == Some(current.as_str()))
        {
            reported = None;
            continue;
        }
        if crate::kube::proxy::select_target_pod_ip(known.values()).is_none()
            || reported.as_deref() == Some(current.as_str())
        {
            continue;
        }
        log::info!(
            "Relay target {current} for config {config_id} is no longer ready; re-deploying the \
             relay against its replacement"
        );
        reported = Some(current);
        manager.signal_recovery(RecoverySignal::TargetChanged);
    }
}

/// Recover a deployment-based proxy by waiting for K8s to restart the pod.
///
/// When the proxy runs as a Deployment, K8s will auto-restart the pod.
/// This function:
/// 1. Checks if the Deployment still exists
/// 2. If deleted, falls back to full re-deployment via [`recover_bare_pod()`]
/// 3. If present, waits up to [`POD_READY_TIMEOUT_SECS`] for a ready pod
/// 4. For UDP: restarts the port forward (UDP streams are single-shot)
/// 5. For TCP: the existing pod_watcher detects the new pod automatically
pub(crate) async fn recover_deployment(
    config: &Config, client: &kube::Client, mode: DatabaseMode, ssl_override: bool,
    cancellation: &CancellationToken, destination: &str, signals: &mut PendingSignals,
) -> anyhow::Result<()> {
    let config_id = config
        .id
        .ok_or_else(|| anyhow::anyhow!("Config has no ID"))?;
    let namespace = &config.namespace;

    let deployments: kube::Api<k8s_openapi::api::apps::v1::Deployment> =
        kube::Api::namespaced(client.clone(), namespace);

    // Only the Deployment the running forwarder is pinned to counts. The
    // process recorded its name in `service` when it started; a timed-out
    // create that later succeeded, or a retry, can leave a second Deployment
    // matching the owner selector, and a started relay in that one says
    // nothing about the forward, which selects pods by the name it was given.
    let prefix = crate::kube::proxy::proxy_resource_prefix();
    let recorded = active_relay_name(config_id)
        .or_else(|| config.service.clone())
        .filter(|name| name.starts_with(&prefix))
        .ok_or_else(|| anyhow::anyhow!("Config {config_id} records no proxy deployment name"))?;
    let owner_selector = crate::kube::proxy::proxy_owner_selector(&config_id.to_string(), mode)
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    let deployment = deployments
        .list(&kube::api::ListParams::default().labels(&owner_selector))
        .await
        .map_err(|e| anyhow::anyhow!("Failed to query deployment for config {}: {}", config_id, e))?
        .items
        .into_iter()
        .find(|deployment| {
            deployment.metadata.deletion_timestamp.is_none()
                && deployment.metadata.name.as_deref() == Some(recorded.as_str())
        });

    let Some(deployment) = deployment else {
        log::warn!(
            "Proxy deployment not found, falling back to bare pod recovery for config {}",
            config_id
        );
        return recover_bare_pod(
            config,
            client,
            mode,
            ssl_override,
            cancellation,
            destination,
            signals,
        )
        .await;
    };
    let container_name = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref())
        .and_then(crate::kube::proxy::relay_container_name)
        .ok_or_else(|| anyhow::anyhow!("Proxy deployment has no relay container"))?;
    let hashed_name = deployment
        .metadata
        .name
        .ok_or_else(|| anyhow::anyhow!("Proxy deployment has no name"))?;

    let pods: kube::Api<k8s_openapi::api::core::v1::Pod> =
        kube::Api::namespaced(client.clone(), namespace);
    let watcher = kube_runtime::watcher(
        pods,
        kube_runtime::watcher::Config::default()
            .labels(&format!("app={hashed_name},{owner_selector}")),
    )
    .default_backoff()
    .applied_objects();
    futures::pin_mut!(watcher);
    let customized = kftray_commons::utils::manifests::deployment_manifest_is_customized();
    tokio::time::timeout(Duration::from_secs(POD_READY_TIMEOUT_SECS), async {
        while let Some(event) = watcher.next().await {
            let pod = match event {
                Ok(pod) => pod,
                Err(error) => {
                    log::debug!("Retrying the recovery pod watch for config {config_id}: {error}");
                    continue;
                }
            };
            if crate::kube::proxy::relay_started(Some(&pod), &container_name, customized) {
                if config.protocol.eq_ignore_ascii_case("udp") {
                    cleanup_child_processes_for_config(config_id).await?;
                    signals.discard_stale(false);
                    // Registered for the whole restart: between the
                    // CHILD_PROCESSES cleanup above and the fresh entry this
                    // call inserts, nothing else marks this config active,
                    // and it also keeps a concurrent manual start from
                    // racing a second relay into existence for it.
                    let (mut queued, mut rejected) =
                        crate::kube::proxy::register_start_batch(vec![config.clone()]);
                    let Some((_, startup)) = queued.pop() else {
                        let error = rejected
                            .pop()
                            .map(|(_, error)| error)
                            .unwrap_or_else(|| "Failed to register recovery startup".to_string());
                        return Err(anyhow::anyhow!(error));
                    };

                    // Re-run the same duplicate / already-running / other-process /
                    // existence checks a normal start goes through: recovery
                    // re-enters the start path outside
                    // `process_single_proxy_config` and would otherwise race a
                    // second relay into existence for a config another process,
                    // or another start, already owns.
                    if let Err(error) =
                        crate::kube::proxy::verify_start_preconditions(config_id, mode).await
                    {
                        drop(startup);
                        return Err(anyhow::anyhow!(error));
                    }

                    let mut current_config = config.clone();
                    current_config.service = Some(hashed_name.clone());
                    // Pinned to the server the relay was recovered on: the
                    // listener resolves the context again, and the cached
                    // client can have expired since the check at the start.
                    //
                    // Also races the freshly registered PendingStart's own
                    // cancellation: stop-all and a per-config stop cancel every
                    // `STARTING_PROXIES` entry, and this restart must abort on
                    // that signal even if it ever runs without the recovery
                    // manager's own token also firing.
                    let result = tokio::select! {
                        biased;
                        _ = startup.cancellation().cancelled() => {
                            Err(format!("Re-deployment cancelled for config {config_id}"))
                        }
                        result = crate::kube::start::start_config_cancellable(
                            current_config,
                            "udp",
                            mode,
                            ssl_override,
                            Some(cancellation),
                            Some(destination.to_owned()),
                        ) => result,
                    };
                    drop(startup);
                    result.map_err(anyhow::Error::msg)?;
                } else {
                    signals.discard_stale(false);
                }
                return Ok::<_, anyhow::Error>(());
            }
        }
        Err(anyhow::anyhow!(
            "Pod watch ended before deployment {hashed_name} recovered"
        ))
    })
    .await
    .map_err(|_| anyhow::anyhow!("Timed out waiting for deployment {hashed_name} to recover"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake API server for recovering `deployment`, whose relay pod has
    /// started. Each request whose path contains `gated` is reported on the
    /// returned channel and answered once `replies` has a permit.
    async fn serve_recovery_api(
        deployment: String, gated: &'static str, replies: Arc<tokio::sync::Semaphore>,
    ) -> (
        std::net::SocketAddr,
        tokio_util::task::AbortOnDropHandle<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        use tokio::io::{
            AsyncReadExt,
            AsyncWriteExt,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (gated_tx, gated_rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0; 1024];
                    let count = socket.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|part| part == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(request).unwrap();
                let path = request.split_whitespace().nth(1).unwrap();
                if path.contains(gated) {
                    let _ = gated_tx.send(());
                    replies.acquire().await.unwrap().forget();
                }
                let body = if path.contains("/deployments") {
                    serde_json::json!({
                        "metadata": {"resourceVersion": "1"},
                        "items": [{
                            "metadata": {"name": deployment},
                            "spec": {"template": {"spec": {"containers": [{
                                "name": "kftray-relay",
                                "env": [{"name": "LOCAL_PORT", "value": "8080"}]
                            }]}}}
                        }]
                    })
                } else if path.contains("/pods") {
                    serde_json::json!({
                        "metadata": {"resourceVersion": "1"},
                        "items": [{
                            "metadata": {"name": format!("{deployment}-pod")},
                            "status": {
                                "phase": "Running",
                                "conditions": [{"type": "Ready", "status": "True"}],
                                "containerStatuses": [{
                                    "name": "kftray-relay", "started": true,
                                    "ready": true, "restartCount": 0,
                                    "image": "kftray-server", "imageID": ""
                                }]
                            }
                        }]
                    })
                } else {
                    assert_eq!(path, "/version");
                    serde_json::json!({
                        "major": "1", "minor": "30", "gitVersion": "v1.30.0",
                        "gitCommit": "x", "gitTreeState": "clean", "buildDate": "x",
                        "goVersion": "x", "compiler": "gc", "platform": "linux/amd64"
                    })
                }
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }));
        (address, server, gated_rx)
    }

    /// A forward through `deployment` on the API server at `address`, saved in
    /// memory, with the kubeconfig file it names.
    async fn relay_config(
        address: std::net::SocketAddr, deployment: &str, protocol: &str,
    ) -> (Config, tempfile::NamedTempFile) {
        let kubeconfig = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(kubeconfig.path(), format!(
            "apiVersion: v1\nkind: Config\ncurrent-context: ctx\ncontexts:\n- name: ctx\n  context:\n    cluster: c\n    user: u\nclusters:\n- name: c\n  cluster:\n    server: http://{address}\nusers:\n- name: u\n  user: {{}}\n"
        )).unwrap();
        let free_port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut config = Config {
            kubeconfig: Some(kubeconfig.path().to_string_lossy().into_owned()),
            context: Some("ctx".to_string()),
            namespace: "default".to_string(),
            protocol: protocol.to_string(),
            workload_type: Some("proxy".to_string()),
            remote_address: Some("db.internal".to_string()),
            service: Some(deployment.to_string()),
            local_address: Some("127.0.0.1".to_string()),
            local_port: Some(free_port),
            remote_port: Some(53),
            ..Default::default()
        };
        let id = kftray_commons::utils::config::insert_config_with_mode(
            config.clone(),
            DatabaseMode::Memory,
        )
        .await
        .unwrap();
        config.id = Some(id);
        (config, kubeconfig)
    }

    #[tokio::test]
    async fn successful_recovery_discards_only_the_signals_it_repaired() {
        use tokio::sync::Semaphore;
        use tokio_util::task::AbortOnDropHandle;

        crate::ssl::ensure_crypto_provider_installed();
        let _db = kftray_commons::test_utils::test_db().await;
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;

        for (queued_signals, target_changed) in [(2, false), (32, false), (2, true)] {
            let deployment = format!("{}tcp-1-a", crate::kube::proxy::proxy_resource_prefix());
            let replies = Arc::new(Semaphore::new(0));
            let (address, _server, mut lookups_rx) =
                serve_recovery_api(deployment.clone(), "/deployments", Arc::clone(&replies)).await;
            let (config, _kubeconfig) = relay_config(address, &deployment, "tcp").await;
            let id = config.id.unwrap();
            let client_key = crate::kube::shared_client::ServiceClientKey::new(
                config.context.clone(),
                config.kubeconfig.clone(),
            );
            let manager = Arc::new(ProxyRecoveryManager::new(
                config,
                ProxyType::Deployment,
                DatabaseMode::Memory,
                false,
                crate::kube::client::cluster_identity(
                    &format!("http://{address}").parse().unwrap(),
                ),
            ));
            let rx = manager.subscribe_recovery_signals();
            let runner = Arc::clone(&manager);
            let handle = AbortOnDropHandle::new(tokio::spawn(async move {
                runner.run_recovery_loop_with_rx(rx).await;
            }));
            manager.signal_recovery(RecoverySignal::StreamFailed);
            tokio::time::timeout(Duration::from_secs(10), lookups_rx.recv())
                .await
                .unwrap()
                .unwrap();
            for index in 0..queued_signals {
                manager.signal_recovery(if index % 2 == 0 {
                    RecoverySignal::StreamFailed
                } else {
                    RecoverySignal::PodDied
                });
            }
            if target_changed {
                manager.signal_recovery(RecoverySignal::TargetChanged);
            }
            replies.add_permits(1);
            let next_round = tokio::time::timeout(
                Duration::from_secs(BASE_BACKOFF_SECS + 2),
                lookups_rx.recv(),
            )
            .await
            .is_ok();
            if !next_round {
                assert_eq!(*manager.state.read().await, RecoveryState::Monitoring);
                manager.signal_recovery(RecoverySignal::HealthCheckFailed);
                tokio::time::timeout(Duration::from_secs(10), lookups_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                replies.add_permits(1);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while *manager.state.read().await != RecoveryState::Monitoring {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            }
            manager.cancel();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .unwrap()
                .unwrap();
            remove_recovery_lock(id);
            crate::kube::shared_client::SHARED_CLIENT_MANAGER.invalidate_client(&client_key);
            assert_eq!(
                next_round, target_changed,
                "{queued_signals} queued signals, destination change queued: {target_changed}"
            );
        }
    }

    #[tokio::test]
    async fn udp_recovery_keeps_failures_from_the_restarted_forward() {
        crate::ssl::ensure_crypto_provider_installed();
        let _db = kftray_commons::test_utils::test_db().await;
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;

        let deployment = format!("{}udp-1-a", crate::kube::proxy::proxy_resource_prefix());
        let replies = Arc::new(tokio::sync::Semaphore::new(0));
        let (address, _server, mut forwards) =
            serve_recovery_api(deployment.clone(), "/portforward", Arc::clone(&replies)).await;
        let (config, _kubeconfig) = relay_config(address, &deployment, "udp").await;
        let cluster_url: http::Uri = format!("http://{address}").parse().unwrap();
        let client = kube::Client::try_from(kube::Config::new(cluster_url.clone())).unwrap();
        let destination = crate::kube::client::cluster_identity(&cluster_url);
        let (signal_tx, signal_rx) = tokio::sync::broadcast::channel(16);
        let mut signals = PendingSignals::new(signal_rx);
        signal_tx.send(RecoverySignal::PodDied).unwrap();
        let cancellation = CancellationToken::new();

        let _ = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                recover_deployment(
                    &config,
                    &client,
                    DatabaseMode::Memory,
                    false,
                    &cancellation,
                    &destination,
                    &mut signals,
                ),
                async {
                    forwards.recv().await.unwrap();
                    signal_tx.send(RecoverySignal::StreamFailed).unwrap();
                    replies.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
                },
            )
        })
        .await
        .unwrap();
        crate::port_forward::CHILD_PROCESSES.remove(&config.id.unwrap());
        crate::kube::shared_client::SHARED_CLIENT_MANAGER.invalidate_client(
            &crate::kube::shared_client::ServiceClientKey::new(
                config.context.clone(),
                config.kubeconfig.clone(),
            ),
        );

        assert_eq!(signals.rx.try_recv(), Ok(RecoverySignal::StreamFailed));
        assert_eq!(
            signals.rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        );
    }

    #[tokio::test]
    async fn test_recovery_loop_cancels_cleanly() {
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        use std::time::Duration;

        let config = kftray_commons::models::config_model::Config {
            id: Some(9999),
            service: Some("test-svc".to_string()),
            namespace: "default".to_string(),
            protocol: "tcp".to_string(),
            ..Default::default()
        };
        let manager = Arc::new(ProxyRecoveryManager::new(
            config,
            ProxyType::BarePod,
            DatabaseMode::Memory,
            false,
            "http://127.0.0.1:1/".to_string(),
        ));
        let manager_clone = Arc::clone(&manager);

        let loop_handle = tokio::spawn(async move {
            manager_clone.run_recovery_loop().await;
        });

        // Give the loop time to start and enter Monitoring state
        tokio::time::sleep(Duration::from_millis(50)).await;

        manager.cancel();

        tokio::time::timeout(Duration::from_secs(5), loop_handle)
            .await
            .expect("Loop should exit within 5 seconds")
            .expect("Loop task should not panic");
    }

    #[tokio::test]
    async fn recovery_does_not_redeploy_while_the_old_listener_holds_the_port() {
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        let id = 410_091;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel::<()>();
        let owner = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let _ = started.send(());
            let _ = held.recv();
            Ok(())
        });
        running.await.unwrap();
        crate::port_forward::CHILD_PROCESSES.insert(
            id,
            crate::port_forward::PortForwardProcess::new(owner, id.to_string()),
        );

        let error = cleanup_child_processes_for_config(id)
            .await
            .expect_err("a redeploy would bind the port the old listener still holds");

        assert!(error.to_string().contains("may still be in use"), "{error}");
        assert!(!crate::port_forward::CHILD_PROCESSES.contains_key(&id));
        drop(release);
        cleanup_child_processes_for_config(id)
            .await
            .expect("with nothing registered the next attempt may proceed");
    }

    // ====================================================================
    // T14: ProxyRecoveryManager + retry logic tests
    // ====================================================================

    fn make_test_config(id: i64) -> kftray_commons::models::config_model::Config {
        kftray_commons::models::config_model::Config {
            id: Some(id),
            kubeconfig: Some("/nonexistent/path/kubeconfig".to_string()),
            namespace: "default".to_string(),
            protocol: "tcp".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_recovery_loop_exhausts_retries_and_sets_failed() {
        let _db = kftray_commons::test_utils::test_db().await;
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        tokio::time::pause();

        let config = make_test_config(5555);
        let manager = Arc::new(ProxyRecoveryManager::new(
            config,
            ProxyType::BarePod,
            DatabaseMode::Memory,
            false,
            "http://127.0.0.1:1/".to_string(),
        ));
        let manager_clone = Arc::clone(&manager);
        let handle = tokio::spawn(async move {
            manager_clone.run_recovery_loop().await;
        });

        // Wait for Monitoring state
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Trigger recovery — do_recovery_attempt() will fail (no K8s cluster)
        manager.signal_recovery(RecoverySignal::PodDied);
        // Poll until state is Failed. Each iteration advances virtual time
        // (for backoff sleeps) and yields for async I/O processing.
        let wall_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            tokio::time::advance(Duration::from_millis(500)).await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            let state = manager.state.read().await;
            if matches!(*state, RecoveryState::Failed { .. }) {
                break;
            }
            drop(state);
            assert!(
                std::time::Instant::now() < wall_deadline,
                "Timed out (30s wall clock) waiting for Failed state"
            );
        }

        // Verify state is Failed with correct attempt count
        let state = manager.state.read().await;
        match &*state {
            RecoveryState::Failed { total_attempts, .. } => {
                assert_eq!(
                    *total_attempts, MAX_RECOVERY_ATTEMPTS,
                    "Should have exhausted all {} attempts",
                    MAX_RECOVERY_ATTEMPTS
                );
            }
            other => panic!(
                "Expected Failed state after exhausting retries, got {:?}",
                other
            ),
        }
        drop(state);

        manager.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        RECOVERY_LOCKS.remove(&5555);
    }

    #[tokio::test]
    async fn test_signal_recovery_triggers_loop() {
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        tokio::time::pause();

        let config = make_test_config(7777);
        let manager = Arc::new(ProxyRecoveryManager::new(
            config,
            ProxyType::Deployment,
            DatabaseMode::Memory,
            false,
            "http://127.0.0.1:1/".to_string(),
        ));
        let manager_clone = Arc::clone(&manager);

        let handle = tokio::spawn(async move {
            manager_clone.run_recovery_loop().await;
        });

        // Wait for loop to enter Monitoring
        tokio::time::sleep(Duration::from_millis(10)).await;
        {
            let state = manager.state.read().await;
            assert_eq!(
                *state,
                RecoveryState::Monitoring,
                "Loop should start in Monitoring state"
            );
        }

        // Send recovery signal
        manager.signal_recovery(RecoverySignal::StreamFailed);

        // Give the spawned task enough scheduling opportunities to
        // receive signal → acquire lock → enter retry loop → set Retrying state
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }

        // Verify state transitioned to Retrying (attempt 1)
        {
            let state = manager.state.read().await;
            assert!(
                matches!(*state, RecoveryState::Retrying { attempt: 1, .. }),
                "Expected Retrying{{attempt:1}} after signal, got {:?}",
                *state
            );
        }

        // Clean up
        manager.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        RECOVERY_LOCKS.remove(&7777);
    }

    // ====================================================================
    // T16: Recovery coordination tests
    // ====================================================================

    #[tokio::test]
    async fn test_recovery_lock_serializes_same_config() {
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        let config_id = 11111i64;
        let lock = acquire_recovery_lock(config_id).await;
        let guard = lock.lock().await; // Hold the lock

        let lock2 = acquire_recovery_lock(config_id).await;

        // Second attempt for the SAME config_id should block (timeout = proof of
        // blocking)
        let try_result = tokio::time::timeout(Duration::from_millis(50), lock2.lock()).await;

        assert!(
            try_result.is_err(),
            "Second lock attempt should timeout (blocked by first)"
        );
        drop(try_result);

        drop(guard); // Release first lock

        // Now second should succeed immediately
        let try_result2 = tokio::time::timeout(Duration::from_millis(50), lock2.lock()).await;

        assert!(
            try_result2.is_ok(),
            "Second lock should succeed after first released"
        );
        drop(try_result2);

        remove_recovery_lock(config_id);
        drop(lock);
        drop(lock2);
        remove_recovery_lock(config_id);
    }

    #[tokio::test]
    async fn test_recovery_lock_parallel_different_configs() {
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        let config_a = 22222i64;
        let config_b = 33333i64;

        // Acquire locks for two different config_ids simultaneously
        let lock_a = acquire_recovery_lock(config_a).await;
        let lock_b = acquire_recovery_lock(config_b).await;

        // Hold lock A
        let _guard_a = lock_a.lock().await;

        // Lock B should succeed immediately (different config_id = different mutex)
        let try_result_b = tokio::time::timeout(Duration::from_millis(50), lock_b.lock()).await;

        assert!(
            try_result_b.is_ok(),
            "Lock for different config_id should not block"
        );

        // Verify they are different Arc instances (different mutexes)
        assert!(
            !Arc::ptr_eq(&lock_a, &lock_b),
            "Different config_ids should have different lock instances"
        );
        drop(try_result_b);

        // Cleanup
        remove_recovery_lock(config_a);
        remove_recovery_lock(config_b);
        drop(_guard_a);
        drop(lock_a);
        drop(lock_b);
        remove_recovery_lock(config_a);
        remove_recovery_lock(config_b);
    }

    #[tokio::test]
    async fn removing_an_active_lock_does_not_allow_overlapping_operations() {
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        let id = 410_041;
        let first = acquire_recovery_lock(id).await;
        let guard = first.lock().await;
        remove_recovery_lock(id);
        let second = acquire_recovery_lock(id).await;
        assert!(second.try_lock().is_err());
        drop(guard);
        assert!(second.try_lock().is_ok());
        drop(first);
        drop(second);
        remove_recovery_lock(id);
    }

    #[tokio::test]
    async fn recovery_uses_the_deployment_the_forwarder_is_pinned_to() {
        use http::{
            Method,
            Request,
            Response,
        };
        use kube::client::Body;

        let (service, mut requests) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let client = kube::Client::new(service, "default");
        let config = Config {
            id: Some(420_051),
            namespace: "default".to_string(),
            service: Some("stale-deployment-name".to_string()),
            protocol: "tcp".to_string(),
            ..Config::default()
        };
        let prefix = crate::kube::proxy::proxy_resource_prefix();
        let owned: Vec<String> = ["a", "b"]
            .iter()
            .map(|suffix| format!("{prefix}tcp-1-{suffix}"))
            .collect();
        let expected = owned.clone();
        let prefix_for_server = prefix.clone();
        let installation_id =
            kftray_commons::utils::config_dir::owner_identity(DatabaseMode::Memory)
                .await
                .expect("owner identity");
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let prefix = prefix_for_server;
            for name in expected {
                let (request, send) = requests.next_request().await.unwrap();
                assert_eq!(request.method(), Method::GET);
                assert_eq!(
                    request.uri().path(),
                    "/apis/apps/v1/namespaces/default/deployments"
                );
                let query = request.uri().query().unwrap_or_default();
                assert!(
                    query.contains("labelSelector=")
                        && query.contains("config_id")
                        && query.contains("420051")
                        && query.contains(installation_id.as_str()),
                    "recovery must not select another installation's deployment: {query}"
                );
                let relay = serde_json::json!({
                    "spec": {"template": {"spec": {"containers": [{
                        "name": "kftray-relay",
                        "env": [{"name": "LOCAL_PORT", "value": "8080"}]
                    }]}}}
                });
                send.send_response(Response::builder().body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "metadata":{"resourceVersion":"1"},
                        "items":[
                            {"metadata":{"name":format!("{name}-retiring"),"deletionTimestamp":"2026-09-11T00:00:00Z"},"spec":relay["spec"]},
                            {"metadata":{"name":"someone-elses-deployment"},"spec":relay["spec"]},
                            {"metadata":{"name":format!("{prefix}tcp-1-leftover")},"spec":relay["spec"]},
                            {"metadata":{"name":name},"spec":relay["spec"]}
                        ]
                    })).unwrap()
                )).unwrap());

                let (request, send) = requests.next_request().await.unwrap();
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), "/api/v1/namespaces/default/pods");
                let query = request.uri().query().unwrap_or_default();
                assert!(
                    query.contains("labelSelector=")
                        && query.contains(&name)
                        && query.contains("config_id")
                        && query.contains("420051")
                        && query.contains(installation_id.as_str()),
                    "{query}"
                );
                send.send_response(
                    Response::builder()
                        .body(Body::from(
                            serde_json::to_vec(&serde_json::json!({
                                "metadata":{"resourceVersion":"1"},
                                "items":[{
                                    "metadata":{"name":format!("{name}-pod")},
                                    "status":{
                                        "phase":"Running",
                                        "conditions":[{"type":"Ready","status":"False"}],
                                        "containerStatuses":[{
                                            "name":"kftray-relay",
                                            "started":true,
                                            "ready":false,
                                            "restartCount":0,
                                            "image":"kftray-server",
                                            "imageID":""
                                        }]
                                    }
                                }]
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                );
            }
        }));
        let cancellation = CancellationToken::new();
        let (_signal_tx, signal_rx) = tokio::sync::broadcast::channel(1);
        let mut signals = PendingSignals::new(signal_rx);
        let _guard = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            for name in &owned {
                // What the forwarder is actually pinned to lives with the
                // registered process, not with the manager's stale copy.
                let task = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
                let mut process = crate::port_forward::PortForwardProcess::new(
                    task,
                    config.id.unwrap().to_string(),
                );
                process.set_config(Config {
                    service: Some(name.clone()),
                    ..config.clone()
                });
                crate::port_forward::CHILD_PROCESSES.insert(config.id.unwrap(), process);
                recover_deployment(
                    &config,
                    &client,
                    DatabaseMode::Memory,
                    false,
                    &cancellation,
                    "http://127.0.0.1:1/",
                    &mut signals,
                )
                .await
                .unwrap();
            }
            server.await.unwrap();
        })
        .await
        .unwrap();
        crate::port_forward::CHILD_PROCESSES.remove(&config.id.unwrap());
    }

    #[tokio::test]
    async fn exhausted_recovery_stops_the_forward_and_releases_its_listener() {
        let _db = kftray_commons::test_utils::test_db().await;
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;

        let mut config = Config {
            kubeconfig: Some("/nonexistent/path/kubeconfig".to_string()),
            namespace: "default".to_string(),
            protocol: "tcp".to_string(),
            workload_type: Some("proxy".to_string()),
            remote_address: Some("db.internal".to_string()),
            context: Some("ctx".to_string()),
            ..Default::default()
        };
        let id = kftray_commons::utils::config::insert_config_with_mode(
            config.clone(),
            DatabaseMode::Memory,
        )
        .await
        .unwrap();
        config.id = Some(id);
        kftray_commons::utils::config_state::update_config_state_with_mode(
            &kftray_commons::models::config_state_model::ConfigState::new(id, true),
            DatabaseMode::Memory,
        )
        .await
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _keep = listener;
            std::future::pending::<anyhow::Result<()>>().await
        });
        crate::port_forward::CHILD_PROCESSES.insert(
            id,
            crate::port_forward::PortForwardProcess::new(task, id.to_string()),
        );

        tokio::time::pause();
        let manager = Arc::new(ProxyRecoveryManager::new(
            config,
            ProxyType::BarePod,
            DatabaseMode::Memory,
            false,
            "http://127.0.0.1:1/".to_string(),
        ));
        let runner = Arc::clone(&manager);
        let handle = tokio::spawn(async move { runner.run_recovery_loop().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        manager.signal_recovery(RecoverySignal::PodDied);
        let wall_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !handle.is_finished() {
            assert!(
                std::time::Instant::now() < wall_deadline,
                "Timed out (30s wall clock) waiting for the recovery loop to give up"
            );
            tokio::time::advance(Duration::from_millis(500)).await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
        }
        tokio::time::resume();

        let state =
            kftray_commons::utils::config_state::read_config_states_with_mode(DatabaseMode::Memory)
                .await
                .unwrap()
                .into_iter()
                .find(|s| s.config_id == id)
                .unwrap();
        let registered = crate::port_forward::CHILD_PROCESSES.contains_key(&id);
        let rebind = std::net::TcpListener::bind(addr)
            .map(|_| ())
            .map_err(|e| e.kind());
        let start = crate::kube::proxy::verify_start_preconditions(id, DatabaseMode::Memory).await;

        RECOVERY_LOCKS.remove(&id);
        if let Some((_, mut process)) = crate::port_forward::CHILD_PROCESSES.remove(&id) {
            let _ = process.cleanup_and_abort().await;
        }

        assert!(matches!(
            *manager.state.read().await,
            RecoveryState::Failed { .. }
        ));
        assert!(!state.is_running);
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("Recovery failed after")),
            "{:?}",
            state.last_error
        );
        assert!(
            !registered,
            "row shows stopped but the process is still registered"
        );
        assert_eq!(rebind, Ok(()));
        assert!(start.is_ok(), "{start:?}");
    }

    #[tokio::test]
    async fn exhausted_recovery_retries_a_stop_that_left_the_process_registered() {
        let _db = kftray_commons::test_utils::test_db().await;
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _env = kftray_commons::test_utils::EnvVarGuard::set(
            "KFTRAY_CONFIG",
            dir.path().to_str().unwrap(),
        );
        kftray_commons::utils::db::init().await.unwrap();
        kftray_commons::utils::migration::migrate_configs(None)
            .await
            .unwrap();

        let mut config = Config {
            kubeconfig: Some("/nonexistent/path/kubeconfig".to_string()),
            namespace: "default".to_string(),
            protocol: "tcp".to_string(),
            workload_type: Some("proxy".to_string()),
            remote_address: Some("db.internal".to_string()),
            context: Some("ctx".to_string()),
            ..Default::default()
        };
        let id = kftray_commons::utils::config::insert_config_with_mode(
            config.clone(),
            DatabaseMode::File,
        )
        .await
        .unwrap();
        config.id = Some(id);
        kftray_commons::utils::config_state::update_config_state_with_mode(
            &kftray_commons::models::config_state_model::ConfigState::new(id, true),
            DatabaseMode::File,
        )
        .await
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _keep = listener;
            std::future::pending::<anyhow::Result<()>>().await
        });
        crate::port_forward::CHILD_PROCESSES.insert(
            id,
            crate::port_forward::PortForwardProcess::new(task, id.to_string()),
        );

        // A file where the lock directory belongs fails every `lock_config` at
        // once, as a lock another instance holds past the wait would.
        let blocker = dir.path().join("locks");
        std::fs::write(&blocker, "").unwrap();

        async fn row(id: i64) -> kftray_commons::models::config_state_model::ConfigState {
            kftray_commons::utils::config_state::read_config_states_with_mode(DatabaseMode::File)
                .await
                .unwrap()
                .into_iter()
                .find(|s| s.config_id == id)
                .unwrap()
        }
        // The database answers on its own threads in real time while the
        // clock here is paused, so each step leaves them a moment to reply.
        async fn step() {
            tokio::time::advance(Duration::from_millis(500)).await;
            std::thread::sleep(std::time::Duration::from_millis(2));
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
        }

        tokio::time::pause();
        let manager = Arc::new(ProxyRecoveryManager::new(
            config,
            ProxyType::BarePod,
            DatabaseMode::File,
            false,
            "http://127.0.0.1:1/".to_string(),
        ));
        RECOVERY_MANAGERS.insert(id, Arc::clone(&manager));
        let runner = Arc::clone(&manager);
        let handle = tokio::spawn(async move { runner.run_recovery_loop().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        manager.signal_recovery(RecoverySignal::PodDied);

        let wall_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut blocked = None;
        while !handle.is_finished() {
            assert!(
                std::time::Instant::now() < wall_deadline,
                "Timed out (30s wall clock) waiting for the stop after failed recovery"
            );
            step().await;
            if matches!(*manager.state.read().await, RecoveryState::Failed { .. }) {
                // A paused clock jumps ahead while the test waits on the pool, which
                // fires its acquire timeout before the database answers.
                tokio::time::resume();
                let state = row(id).await;
                tokio::time::pause();
                if state
                    .last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("after failed recovery"))
                {
                    blocked = Some((
                        state,
                        crate::port_forward::CHILD_PROCESSES.contains_key(&id),
                    ));
                    break;
                }
            }
        }
        if blocked.is_some() {
            std::fs::remove_file(&blocker).unwrap();
            while !handle.is_finished() {
                assert!(
                    std::time::Instant::now() < wall_deadline,
                    "Timed out (30s wall clock) waiting for the retried stop"
                );
                step().await;
            }
        }
        tokio::time::resume();

        let state = row(id).await;
        let registered = crate::port_forward::CHILD_PROCESSES.contains_key(&id);
        let manager_registered = RECOVERY_MANAGERS.contains_key(&id);
        let rebind = std::net::TcpListener::bind(addr)
            .map(|_| ())
            .map_err(|e| e.kind());
        let start = crate::kube::proxy::verify_start_preconditions(id, DatabaseMode::File).await;

        RECOVERY_MANAGERS.remove(&id);
        RECOVERY_LOCKS.remove(&id);
        if let Some((_, mut process)) = crate::port_forward::CHILD_PROCESSES.remove(&id) {
            let _ = process.cleanup_and_abort().await;
        }

        let Some((blocked_state, registered_while_blocked)) = blocked else {
            panic!(
                "recovery gave up without retrying the failed stop; row: {state:?}, process \
                 registered: {registered}"
            );
        };
        assert!(
            blocked_state.is_running,
            "row shows stopped while the stop has not removed the process"
        );
        assert!(registered_while_blocked);
        assert!(!state.is_running);
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("Recovery failed after")),
            "{:?}",
            state.last_error
        );
        assert!(!registered, "the retried stop left the process registered");
        assert!(!manager_registered);
        assert_eq!(rebind, Ok(()));
        assert!(start.is_ok(), "{start:?}");
    }

    #[tokio::test]
    async fn deleting_a_config_whose_proxy_recovery_is_retrying_is_refused() {
        let _db = kftray_commons::test_utils::test_db().await;
        let _lock = crate::port_forward::PROCESS_TEST_MUTEX.lock().await;
        let id = 410_133;
        let manager = Arc::new(ProxyRecoveryManager::new(
            Config {
                id: Some(id),
                ..Config::default()
            },
            ProxyType::BarePod,
            DatabaseMode::Memory,
            false,
            "http://127.0.0.1:1/".to_string(),
        ));
        *manager.state.write().await = RecoveryState::Retrying {
            attempt: 1,
            last_error: "relay pod died".to_string(),
        };
        RECOVERY_MANAGERS.insert(id, manager);

        let deleted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let marker = Arc::clone(&deleted);
        let result =
            crate::kube::stop::delete_configs_if_idle(&[id], DatabaseMode::Memory, || async move {
                marker.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            })
            .await;
        RECOVERY_MANAGERS.remove(&id);

        assert_eq!(
            result,
            Err(format!(
                "Stop these configurations before deleting them: {id}"
            ))
        );
        assert!(!deleted.load(std::sync::atomic::Ordering::Relaxed));
    }
}
