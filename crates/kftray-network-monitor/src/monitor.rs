use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool,
    Ordering,
};
use std::time::{
    Duration,
    Instant,
};

use futures::FutureExt;
use kftray_commons::utils::db_mode::DatabaseMode;
use log::{
    debug,
    error,
    info,
};
use tokio::sync::Mutex;
use tokio::time::sleep;

use crate::config_manager::ConfigManager;
use crate::health::HealthChecker;
use crate::network::NetworkChecker;
use crate::types::{
    MonitorConfig,
    TaskState,
};

static TASK_STATE: tokio::sync::OnceCell<Arc<Mutex<TaskState>>> =
    tokio::sync::OnceCell::const_new();

pub struct NetworkMonitor {
    config: MonitorConfig,
    network_checker: NetworkChecker,
    health_checker: HealthChecker,
    stopped: Arc<AtomicBool>,
    mode: DatabaseMode,
}

struct StopWorkersOnDrop(Arc<AtomicBool>);

impl Drop for StopWorkersOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl NetworkMonitor {
    pub fn new(mode: DatabaseMode) -> Self {
        let config = MonitorConfig::default();
        Self {
            network_checker: NetworkChecker::new(config.clone()),
            health_checker: HealthChecker::new(config.clone()),
            config,
            stopped: Arc::default(),
            mode,
        }
    }

    pub async fn start(self) {
        let _stop_workers = StopWorkersOnDrop(self.stopped.clone());
        info!("Starting network monitor");

        let initial_configs = match ConfigManager::get_active_configs(self.mode).await {
            Ok(configs) => configs,
            Err(e) => {
                error!("Failed to get initial active configs: {e}");
                Vec::new()
            }
        };

        if initial_configs.is_empty() {
            info!(
                "No active port forward configs found, network monitor will idle until configs are started"
            );
        } else {
            info!(
                "Network monitor starting with {} active port forward configs",
                initial_configs.len()
            );
        }

        tokio::join!(self.run_background_monitor(), self.run_main_loop());
    }

    async fn run_main_loop(&self) {
        let mut network_up = self.network_checker.check_connectivity().await;
        let mut failure_count = 0;
        let mut last_health = Instant::now();
        let mut last_fast = Instant::now();

        loop {
            sleep(self.get_sleep_duration(network_up, failure_count)).await;

            let active_configs: Vec<kftray_commons::config_model::Config> =
                (ConfigManager::get_active_configs(self.mode).await).unwrap_or_default();

            if active_configs.is_empty() {
                debug!("No active port forward configs found, network monitor idling");
                self.get_task_state().await.lock().await.reconnect_pending = false;
                sleep(Duration::from_secs(60)).await;
                failure_count = 0;
                continue;
            }

            let is_up = self.network_checker.check_connectivity().await;

            let reconnect_pending = {
                let state = self.get_task_state().await;
                let mut guard = state.lock().await;
                guard.update_network_state(is_up);
                if !network_up && is_up {
                    guard.reconnect_pending = true;
                }
                guard.reconnect_pending
            };

            if !network_up && is_up {
                debug!("Network reconnected (main loop)");
                failure_count = 0;
                last_health = Instant::now();
            } else if network_up && !is_up {
                info!("Network disconnected");
                failure_count = failure_count.saturating_add(1);
            }

            if reconnect_pending {
                if self.should_start_reconnect().await {
                    debug!("Starting reconnection handler from main loop");
                    let monitor = self.clone();
                    tokio::spawn(async move {
                        monitor.handle_reconnect_with_state().await;
                    });
                } else {
                    debug!("Reconnection pending - rate limited or network unstable");
                }
            }

            if network_up && last_health.elapsed() > self.config.health_interval {
                if self.should_start_health_check().await {
                    let monitor = self.clone();
                    tokio::spawn(async move {
                        monitor.check_health_with_state().await;
                    });
                }
                last_health = Instant::now();
            }

            if network_up && failure_count > 0 && last_fast.elapsed() > self.config.sleep_up {
                if self.should_start_health_check().await {
                    let monitor = self.clone();
                    let fast_check =
                        tokio::spawn(async move { monitor.check_health_fast_with_state().await });
                    if fast_check.await.is_ok_and(|failed| failed.is_empty()) {
                        failure_count = failure_count.saturating_sub(1);
                    }
                }
                last_fast = Instant::now();
            }

            network_up = is_up;
        }
    }

    async fn run_background_monitor(&self) {
        info!("Starting background monitor");
        let mut last_check = Instant::now();
        let mut last_network_state = self.network_checker.check_connectivity().await;
        let mut last_network_info = self.network_checker.get_network_fingerprint().await;

        loop {
            sleep(self.config.monitor_interval).await;

            let active_configs: Vec<kftray_commons::config_model::Config> =
                (ConfigManager::get_active_configs(self.mode).await).unwrap_or_default();

            if active_configs.is_empty() {
                debug!("No active port forward configs found, background monitor idling");
                sleep(Duration::from_secs(120)).await;
                continue;
            }

            let current_network_info = self.network_checker.get_network_fingerprint().await;
            if current_network_info != last_network_info {
                info!(
                    "Network interface change detected (background monitor) - monitoring state changes only"
                );
                last_network_info = current_network_info;
            }

            let current_network_state = self.network_checker.check_connectivity().await;

            if current_network_state != last_network_state {
                info!(
                    "Network state change detected: {last_network_state} -> {current_network_state}"
                );
                if current_network_state {
                    debug!("Network recovered (background monitor)");
                    if self.should_start_reconnect().await {
                        let monitor = self.clone();
                        tokio::spawn(async move {
                            monitor.handle_reconnect_with_state().await;
                        });
                    }
                }
                last_network_state = current_network_state;
            }

            if last_check.elapsed() > self.config.health_interval {
                if self.should_start_health_check().await {
                    let monitor = self.clone();
                    tokio::spawn(async move {
                        monitor.check_health_with_state().await;
                    });
                }
                last_check = Instant::now();
            }
        }
    }

    fn get_sleep_duration(&self, network_up: bool, failure_count: u32) -> Duration {
        match (network_up, failure_count) {
            (true, 0) => self.config.sleep_up,
            (true, _) => self.config.network_timeout,
            (false, _) => self.config.sleep_down,
        }
    }

    async fn handle_reconnect(&self) {
        info!("Handling network reconnection");

        let active_configs = match ConfigManager::get_active_configs(self.mode).await {
            Ok(configs) => configs,
            Err(e) => {
                error!("Failed to get active configs: {e}");
                return;
            }
        };

        if active_configs.is_empty() {
            info!("No active configs to restart");
            return;
        }

        sleep(Duration::from_secs(5)).await;

        if self.stopped.load(Ordering::SeqCst) {
            info!("Network monitor was turned off, skipping the reconnect restart");
            return;
        }

        info!("Restarting {} port forwards", active_configs.len());

        ConfigManager::restart_port_forwards(active_configs, self.mode).await;
    }

    async fn check_health(&self) {
        let active_configs = match ConfigManager::get_active_configs(self.mode).await {
            Ok(configs) => configs,
            Err(_) => return,
        };

        if active_configs.is_empty() {
            return;
        }

        let failed_configs = self
            .health_checker
            .validate_port_forwards(&active_configs)
            .await;

        if !failed_configs.is_empty() {
            let mut confirmed_failed = Vec::new();
            for config in failed_configs {
                sleep(Duration::from_secs(3)).await;

                let mut is_failed = true;
                for _ in 0..3 {
                    if self.health_checker.check_single_port_forward(&config).await {
                        is_failed = false;
                        break;
                    }
                    sleep(Duration::from_secs(1)).await;
                }

                if is_failed {
                    confirmed_failed.push(config);
                }
            }

            if confirmed_failed.is_empty() {
                return;
            }
            if self.stopped.load(Ordering::SeqCst) {
                info!("Network monitor was turned off, skipping the health check restart");
                return;
            }
            info!(
                "Restarting {} confirmed failed port forwards",
                confirmed_failed.len()
            );
            ConfigManager::restart_port_forwards(confirmed_failed, self.mode).await;
        }
    }

    async fn check_health_fast(&self) -> Vec<kftray_commons::models::config_model::Config> {
        let active_configs = match ConfigManager::get_active_configs(self.mode).await {
            Ok(configs) => configs,
            Err(_) => return Vec::new(),
        };

        if active_configs.is_empty() {
            return Vec::new();
        }

        let failed_configs = self
            .health_checker
            .validate_port_forwards_fast(&active_configs)
            .await;

        if !failed_configs.is_empty() {
            info!(
                "Fast check found {} failed port forwards",
                failed_configs.len()
            );
        }

        failed_configs
    }

    async fn get_task_state(&self) -> Arc<Mutex<TaskState>> {
        TASK_STATE
            .get_or_init(|| async { Arc::new(Mutex::new(TaskState::default())) })
            .await
            .clone()
    }

    async fn should_start_reconnect(&self) -> bool {
        let active_configs: Vec<kftray_commons::config_model::Config> =
            (ConfigManager::get_active_configs(self.mode).await).unwrap_or_default();

        if active_configs.is_empty() {
            debug!("Cannot reconnect: no active port forward configs");
            return false;
        }

        let state = self.get_task_state().await;
        let mut guard = state.lock().await;

        if guard.reconnect_in_progress {
            debug!("Cannot reconnect: already in progress");
            return false;
        }

        if !guard.can_reconnect() {
            debug!(
                "Cannot reconnect: circuit breaker tripped (attempts: {}/{})",
                guard.reconnect_attempts, guard.max_reconnect_attempts
            );
            return false;
        }

        if let Some(last) = guard.last_reconnect {
            let elapsed = last.elapsed();
            if elapsed < Duration::from_secs(30) {
                debug!(
                    "Cannot reconnect: only {:.1}s since last reconnect (need 30s)",
                    elapsed.as_secs_f32()
                );
                return false;
            }
        }

        if let Some(stable_since) = guard.network_stable_since {
            let stable_duration = stable_since.elapsed();
            if stable_duration < Duration::from_secs(10) {
                debug!(
                    "Cannot reconnect: network only stable for {:.1}s (need 10s)",
                    stable_duration.as_secs_f32()
                );
                return false;
            }
            debug!(
                "Network stable for {:.1}s, proceeding with reconnect (attempt {}/{})",
                stable_duration.as_secs_f32(),
                guard.reconnect_attempts + 1,
                guard.max_reconnect_attempts
            );
        } else {
            debug!("Cannot reconnect: network not stable");
            return false;
        }

        guard.start_reconnect();
        true
    }

    async fn should_start_health_check(&self) -> bool {
        let active_configs: Vec<kftray_commons::config_model::Config> =
            (ConfigManager::get_active_configs(self.mode).await).unwrap_or_default();

        if active_configs.is_empty() {
            return false;
        }

        let state = self.get_task_state().await;
        let mut guard = state.lock().await;
        if guard.should_health_check() {
            guard.start_health_check();
            true
        } else {
            false
        }
    }

    async fn handle_reconnect_with_state(&self) {
        let state = self.get_task_state().await;

        let result = AssertUnwindSafe(self.handle_reconnect())
            .catch_unwind()
            .await;

        {
            let mut guard = state.lock().await;
            guard.finish_reconnect();
        }

        if let Err(e) = result {
            log::error!("Reconnect handler panicked: {e:?}");
        }
    }

    async fn check_health_with_state(&self) {
        let state = self.get_task_state().await;

        let result = AssertUnwindSafe(self.check_health()).catch_unwind().await;

        {
            let mut guard = state.lock().await;
            guard.finish_health_check();
        }

        if let Err(e) = result {
            log::error!("Health check handler panicked: {e:?}");
        }
    }

    async fn check_health_fast_with_state(
        &self,
    ) -> Vec<kftray_commons::models::config_model::Config> {
        let state = self.get_task_state().await;

        let result = AssertUnwindSafe(self.check_health_fast())
            .catch_unwind()
            .await;

        {
            let mut guard = state.lock().await;
            guard.finish_health_check();
        }

        result.unwrap_or_else(|e| std::panic::resume_unwind(e))
    }
}

impl Clone for NetworkMonitor {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            network_checker: NetworkChecker::new(self.config.clone()),
            health_checker: HealthChecker::new(self.config.clone()),
            stopped: self.stopped.clone(),
            mode: self.mode,
        }
    }
}

pub async fn start_network_monitor(mode: DatabaseMode) {
    let monitor = NetworkMonitor::new(mode);
    monitor.start().await;
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::LazyLock;

    use kftray_commons::models::config_model::Config;
    use kftray_commons::models::config_state_model::ConfigState;
    use kftray_commons::test_utils::{
        EnvVarGuard,
        test_db,
    };
    use kftray_portforward::port_forward::{
        CHILD_PROCESSES,
        PROCESS_TEST_MUTEX,
        PortForwardProcess,
    };

    use super::*;

    static PROBE_ADDR: LazyLock<String> = LazyLock::new(|| {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string()
    });

    async fn register_running_forward(local: &TcpListener, protocol: &str) -> i64 {
        let config = Config {
            service: Some("svc".to_string()),
            namespace: "ns".to_string(),
            local_address: Some("127.0.0.1".to_string()),
            local_port: Some(local.local_addr().unwrap().port()),
            remote_port: Some(80),
            protocol: protocol.to_string(),
            ..Config::default()
        };
        let id = kftray_commons::config::insert_config(config).await.unwrap();
        kftray_commons::utils::config_state::update_config_state(&ConfigState::new(id, true))
            .await
            .unwrap();
        let handle = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        CHILD_PROCESSES.insert(id, PortForwardProcess::new(handle, id.to_string()));
        id
    }

    async fn wait_for_state(state: &Mutex<TaskState>, done: impl Fn(&TaskState) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if done(&*state.lock().await) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn fast_check_after_network_drop_lets_later_health_checks_start() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _env = EnvVarGuard::set("KFTRAY_CONFIG", dir.path().to_str().unwrap());
        kftray_commons::utils::db::init().await.unwrap();
        kftray_commons::utils::migration::migrate_configs(None)
            .await
            .unwrap();

        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let id = register_running_forward(&local, "").await;

        let probe = TcpListener::bind(PROBE_ADDR.as_str()).unwrap();
        let config = MonitorConfig {
            network_endpoints: vec![PROBE_ADDR.as_str()],
            network_timeout: Duration::from_millis(200),
            sleep_up: Duration::from_millis(100),
            sleep_down: Duration::from_millis(100),
            ..MonitorConfig::default()
        };
        let monitor = NetworkMonitor {
            network_checker: NetworkChecker::new(config.clone()),
            health_checker: HealthChecker::new(config.clone()),
            config,
            stopped: Arc::default(),
            mode: DatabaseMode::File,
        };
        let state = monitor.get_task_state().await;
        *state.lock().await = TaskState::default();

        let main_loop = tokio::spawn({
            let monitor = monitor.clone();
            async move { monitor.run_main_loop().await }
        });
        let saw_network_up = wait_for_state(&state, |s| s.last_network_state).await;
        drop(probe);
        let finished = saw_network_up
            && wait_for_state(&state, |s| {
                s.last_health_check.is_some() && !s.health_check_in_progress
            })
            .await;
        main_loop.abort();
        CHILD_PROCESSES.remove(&id);

        assert!(saw_network_up, "the main loop never saw the probe up");
        assert!(
            finished,
            "the fast check that ran after the drop must release the health check slot"
        );
    }

    #[tokio::test]
    async fn main_loop_restarts_forwards_once_the_network_returns() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _env = EnvVarGuard::set("KFTRAY_CONFIG", dir.path().to_str().unwrap());
        kftray_commons::utils::db::init().await.unwrap();
        kftray_commons::utils::migration::migrate_configs(None)
            .await
            .unwrap();

        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let id = register_running_forward(&local, "").await;

        let config = MonitorConfig {
            network_endpoints: vec![PROBE_ADDR.as_str()],
            network_timeout: Duration::from_millis(200),
            sleep_up: Duration::from_millis(100),
            sleep_down: Duration::from_millis(100),
            ..MonitorConfig::default()
        };
        let monitor = NetworkMonitor {
            network_checker: NetworkChecker::new(config.clone()),
            health_checker: HealthChecker::new(config.clone()),
            config,
            stopped: Arc::default(),
            mode: DatabaseMode::File,
        };
        let state = monitor.get_task_state().await;
        *state.lock().await = TaskState::default();

        let main_loop = tokio::spawn({
            let monitor = monitor.clone();
            async move { monitor.run_main_loop().await }
        });
        tokio::time::sleep(Duration::from_millis(600)).await;
        let probe = TcpListener::bind(PROBE_ADDR.as_str()).unwrap();
        let saw_up = wait_for_state(&state, |s| s.last_network_state).await;
        tokio::time::sleep(Duration::from_secs(12)).await;

        let (attempts, last) = {
            let g = state.lock().await;
            (g.reconnect_attempts, g.last_reconnect)
        };
        main_loop.abort();
        drop(probe);
        CHILD_PROCESSES.remove(&id);

        assert!(saw_up, "the main loop never saw the probe come up");
        assert!(
            last.is_some() && attempts == 1,
            "network came back and stayed up for 12s, one reconnect must start \
             (attempts={attempts}, last_reconnect={last:?})"
        );
    }

    fn probing_monitor(health_interval: Duration) -> NetworkMonitor {
        let config = MonitorConfig {
            network_endpoints: vec![PROBE_ADDR.as_str()],
            network_timeout: Duration::from_millis(200),
            sleep_up: Duration::from_millis(100),
            sleep_down: Duration::from_millis(100),
            health_interval,
            ..MonitorConfig::default()
        };
        NetworkMonitor {
            network_checker: NetworkChecker::new(config.clone()),
            health_checker: HealthChecker::new(config.clone()),
            config,
            stopped: Arc::default(),
            mode: DatabaseMode::File,
        }
    }

    async fn init_db() -> (EnvVarGuard, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvVarGuard::set("KFTRAY_CONFIG", dir.path().to_str().unwrap());
        kftray_commons::utils::db::init().await.unwrap();
        kftray_commons::utils::migration::migrate_configs(None)
            .await
            .unwrap();
        (env, dir)
    }

    async fn stop_generations_around_stop(
        id: i64, state: &Mutex<TaskState>, parent: tokio::task::JoinHandle<()>,
        worker_started: impl Fn(&TaskState) -> bool, wait: Duration,
    ) -> (u64, u64) {
        let deadline = Instant::now() + Duration::from_secs(25);
        while !worker_started(&*state.lock().await) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            worker_started(&*state.lock().await),
            "the worker never started"
        );
        parent.abort();
        let _ = parent.await;

        let at_stop = kftray_portforward::kube::stop_generation(id);
        tokio::time::sleep(wait).await;
        let after = kftray_portforward::kube::stop_generation(id);
        CHILD_PROCESSES.remove(&id);
        (at_stop, after)
    }

    #[tokio::test]
    async fn reconnect_started_before_stop_leaves_forwards_running() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let (_env, _dir) = init_db().await;
        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let id = register_running_forward(&local, "tcp").await;
        let monitor = probing_monitor(Duration::from_secs(3600));
        let state = monitor.get_task_state().await;
        *state.lock().await = TaskState::default();

        let parent = tokio::spawn(monitor.start());
        tokio::time::sleep(Duration::from_millis(600)).await;
        let _probe = TcpListener::bind(PROBE_ADDR.as_str()).unwrap();
        let (at_stop, after) = stop_generations_around_stop(
            id,
            &state,
            parent,
            |s| s.reconnect_in_progress,
            Duration::from_secs(7),
        )
        .await;

        assert_eq!(
            at_stop, after,
            "the reconnect worker restarted a forward after the stop"
        );
    }

    #[tokio::test]
    async fn health_check_started_before_stop_leaves_forwards_running() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let (_env, _dir) = init_db().await;
        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let id = register_running_forward(&local, "tcp").await;
        drop(local);
        let _probe = TcpListener::bind(PROBE_ADDR.as_str()).unwrap();
        let monitor = probing_monitor(Duration::from_millis(500));
        let state = monitor.get_task_state().await;
        *state.lock().await = TaskState::default();

        let parent = tokio::spawn(monitor.start());
        let (at_stop, after) = stop_generations_around_stop(
            id,
            &state,
            parent,
            |s| s.health_check_in_progress,
            Duration::from_secs(9),
        )
        .await;

        assert_eq!(
            at_stop, after,
            "the health worker restarted a forward after the stop"
        );
    }

    #[tokio::test]
    async fn health_check_leaves_an_expose_running_while_its_local_app_is_down() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let (_env, _dir) = init_db().await;
        let app_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = Config {
            alias: Some("myapp".to_string()),
            namespace: "default".to_string(),
            local_address: Some("127.0.0.1".to_string()),
            local_port: Some(app_port),
            protocol: "tcp".to_string(),
            workload_type: Some("expose".to_string()),
            exposure_type: Some("public".to_string()),
            kubeconfig: Some("/nonexistent/isolated-test-kubeconfig".to_string()),
            ..Config::default()
        };
        let id = kftray_commons::config::insert_config(config).await.unwrap();
        kftray_commons::utils::config_state::update_config_state(&ConfigState::new(id, true))
            .await
            .unwrap();
        let handle = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        CHILD_PROCESSES.insert(id, PortForwardProcess::new(handle, id.to_string()));

        let before = kftray_portforward::kube::stop_generation(id);
        probing_monitor(Duration::from_secs(3600))
            .check_health()
            .await;
        let after = kftray_portforward::kube::stop_generation(id);
        let registered = CHILD_PROCESSES.contains_key(&id);
        CHILD_PROCESSES.remove(&id);

        assert_eq!(
            before, after,
            "the health check stopped an expose because its local app was down"
        );
        assert!(registered, "the expose must stay registered");
    }

    #[tokio::test]
    async fn stopping_during_a_fast_check_releases_the_health_check_slot() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let (_env, _dir) = init_db().await;
        let mut ids = Vec::new();
        for _ in 0..150 {
            let local = TcpListener::bind("127.0.0.1:0").unwrap();
            ids.push(register_running_forward(&local, "tcp").await);
        }
        let probe = TcpListener::bind(PROBE_ADDR.as_str()).unwrap();
        let monitor = probing_monitor(Duration::from_secs(3600));
        let state = monitor.get_task_state().await;
        *state.lock().await = TaskState::default();

        let parent = tokio::spawn(monitor.clone().start());
        let saw_network_up = wait_for_state(&state, |s| s.last_network_state).await;
        drop(probe);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut fast_check_started = false;
        while saw_network_up && !fast_check_started && Instant::now() < deadline {
            fast_check_started = state.lock().await.health_check_in_progress;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        parent.abort();
        let _ = parent.await;
        let release_deadline = Instant::now() + Duration::from_secs(30);
        while state.lock().await.health_check_in_progress && Instant::now() < release_deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let slot_released = !state.lock().await.health_check_in_progress;
        for id in ids {
            CHILD_PROCESSES.remove(&id);
        }

        assert!(fast_check_started, "the fast check never started");
        assert!(
            slot_released,
            "an aborted fast check kept the health check slot"
        );
    }

    #[test]
    fn a_network_that_comes_back_resets_the_reconnect_breaker() {
        let mut state = TaskState::default();
        state.update_network_state(true);
        for _ in 0..state.max_reconnect_attempts {
            state.start_reconnect();
            state.finish_reconnect();
        }
        assert!(
            !state.can_reconnect(),
            "the breaker must trip after max attempts"
        );

        state.update_network_state(false);
        state.update_network_state(true);

        assert!(
            state.can_reconnect(),
            "a new outage must get a fresh set of reconnect attempts"
        );
    }

    #[tokio::test]
    async fn reconnect_waits_for_a_stable_network_and_then_for_the_rate_limit() {
        let _db = test_db().await;
        let _process = PROCESS_TEST_MUTEX.lock().await;
        let (_env, _dir) = init_db().await;
        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let id = register_running_forward(&local, "tcp").await;
        let monitor = probing_monitor(Duration::from_secs(3600));
        let state = monitor.get_task_state().await;
        *state.lock().await = TaskState::default();
        state.lock().await.update_network_state(true);

        state.lock().await.network_stable_since = Some(Instant::now() - Duration::from_secs(9));
        let while_flapping = monitor.should_start_reconnect().await;
        state.lock().await.network_stable_since = Some(Instant::now() - Duration::from_secs(11));
        let once_stable = monitor.should_start_reconnect().await;
        state.lock().await.finish_reconnect();
        state.lock().await.last_reconnect = Some(Instant::now() - Duration::from_secs(29));
        let inside_the_gap = monitor.should_start_reconnect().await;
        state.lock().await.last_reconnect = Some(Instant::now() - Duration::from_secs(31));
        let after_the_gap = monitor.should_start_reconnect().await;
        CHILD_PROCESSES.remove(&id);

        assert!(!while_flapping, "reconnect started on a network up for 9s");
        assert!(
            once_stable,
            "reconnect did not start on a network up for 11s"
        );
        assert!(
            !inside_the_gap,
            "a second reconnect started 29s after the last one"
        );
        assert!(
            after_the_gap,
            "a second reconnect did not start 31s after the last one"
        );
    }
}
