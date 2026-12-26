use kftray_commons::models::config_model::Config;
use kftray_commons::test_utils::EnvVarGuard;
use kftray_commons::utils::db_mode::DatabaseMode;

use crate::tests::test_logger_state;
use crate::tui::input::{
    ActiveComponent,
    ActiveTable,
    App,
    AppState,
    handle_normal_input,
};

#[tokio::test]
async fn open_key_leaves_the_log_file_to_the_event_loop() {
    let dir = tempfile::tempdir().unwrap();
    let _env = EnvVarGuard::set("KFTRAY_CONFIG", dir.path().to_str().unwrap());
    let log_file = kftray_commons::utils::config_dir::get_log_folder_path()
        .unwrap()
        .join("7_8080.http");

    let mut app = App::new(test_logger_state());
    app.stopped_configs = vec![Config {
        id: Some(7),
        local_port: Some(8080),
        ..Config::default()
    }];
    app.active_component = ActiveComponent::StoppedTable;
    app.active_table = ActiveTable::Stopped;
    app.table_state_stopped.select(Some(0));

    press_open(&mut app).await;
    assert_eq!(app.http_log_to_open, None);
    assert_eq!(app.state, AppState::ShowErrorPopup);

    std::fs::create_dir_all(log_file.parent().unwrap()).unwrap();
    std::fs::write(&log_file, "GET / HTTP/1.1\n").unwrap();
    app.state = AppState::Normal;
    press_open(&mut app).await;
    assert_eq!(app.http_log_to_open, Some(log_file));
    assert_eq!(app.state, AppState::Normal);
}

async fn press_open(app: &mut App) {
    handle_normal_input(
        app,
        crossterm::event::KeyCode::Char('o'),
        DatabaseMode::Memory,
    )
    .await
    .unwrap();
}

#[cfg(unix)]
mod terminal_editor {
    use std::ffi::OsString;

    use kftray_portforward::port_forward::PROCESS_TEST_MUTEX;

    use crate::tui::editor::run_first_editor;

    fn editors(names: &[&str]) -> Vec<OsString> {
        names.iter().map(OsString::from).collect()
    }

    fn interrupt_handler() -> libc::sighandler_t {
        // SAFETY: a null `act` only reads the current handler into `current`.
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGINT, std::ptr::null(), &mut current),
                0
            );
            current.sa_sigaction
        }
    }

    #[tokio::test]
    async fn waits_for_the_first_editor_that_starts() {
        let _lock = PROCESS_TEST_MUTEX.lock().await;
        let dir = tempfile::tempdir().unwrap();
        // `sh` stands in for the editor, so the opened file is what it runs.
        let script = dir.path().join("log.http");
        std::fs::write(&script, "sleep 0.3\necho done >> \"$0.out\"\n").unwrap();

        assert!(run_first_editor(&editors(&["kftui-no-such-editor", "sh", "sh"]), &script).await);

        let output = std::fs::read_to_string(dir.path().join("log.http.out")).unwrap();
        assert_eq!(output, "done\n");
    }

    #[tokio::test]
    async fn reports_when_no_editor_starts() {
        let _lock = PROCESS_TEST_MUTEX.lock().await;
        let path = std::path::Path::new("log.http");

        assert!(!run_first_editor(&editors(&["kftui-no-such-editor"]), path).await);
    }

    #[tokio::test]
    async fn survives_an_interrupt_meant_for_the_editor() {
        let _lock = PROCESS_TEST_MUTEX.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("log.http");
        std::fs::write(&script, "kill -INT $PPID\nkill -QUIT $PPID\n").unwrap();
        let before = interrupt_handler();

        assert!(run_first_editor(&editors(&["sh"]), &script).await);

        assert_eq!(interrupt_handler(), before);
    }
}
