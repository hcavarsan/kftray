use std::path::PathBuf;

use crossterm::event::KeyCode;
use kftray_commons::utils::db_mode::DatabaseMode;

use crate::tests::test_logger_state;
use crate::tui::input::handle_import_file_explorer_input;
use crate::tui::input::{
    App,
    AppState,
    show_confirmation_popup,
    show_error_popup,
};
#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use super::*;
    use crate::tui::input::file_explorer::handle_export_enter_key;
    use crate::tui::input::file_explorer::handle_file_error;
    use crate::tui::input::file_explorer::handle_file_selection;
    use crate::tui::input::file_explorer::handle_file_selection_key;
    use crate::tui::input::file_explorer::handle_import_enter_key;
    use crate::tui::input::handle_export_file_explorer_input;
    use crate::tui::input::handle_export_input_prompt;

    fn setup_file_explorer_app() -> App {
        let mut app = App::new(test_logger_state());
        app.state = AppState::ImportFileExplorerOpen;
        app.selected_file_path = Some(PathBuf::from("/tmp"));
        app
    }

    #[tokio::test]
    async fn test_handle_import_file_explorer_escape() {
        let mut app = setup_file_explorer_app();

        handle_import_file_explorer_input(&mut app, KeyCode::Esc, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.state, AppState::Normal);
    }

    #[tokio::test]
    async fn test_handle_export_file_explorer_escape() {
        let mut app = setup_file_explorer_app();
        app.state = AppState::ExportFileExplorerOpen;

        handle_export_file_explorer_input(&mut app, KeyCode::Esc, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.state, AppState::Normal);
    }

    #[tokio::test]
    async fn test_handle_export_file_explorer_enter() {
        let mut app = setup_file_explorer_app();
        app.state = AppState::ExportFileExplorerOpen;

        handle_export_file_explorer_input(&mut app, KeyCode::Enter, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.state, AppState::ShowInputPrompt);
    }

    #[tokio::test]
    async fn test_handle_export_input_prompt() {
        let _db = kftray_commons::test_utils::test_db().await;
        let mut app = setup_file_explorer_app();
        app.state = AppState::ShowInputPrompt;
        app.input_buffer = "test.json".to_string();

        handle_export_input_prompt(&mut app, KeyCode::Enter, DatabaseMode::File)
            .await
            .unwrap();

        assert!(
            app.state == AppState::ShowConfirmationPopup || app.state == AppState::ShowErrorPopup,
            "App state should be either ShowConfirmationPopup or ShowErrorPopup after export"
        );

        let mut app = setup_file_explorer_app();
        app.state = AppState::ShowInputPrompt;

        handle_export_input_prompt(&mut app, KeyCode::Esc, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.state, AppState::Normal);

        let mut app = setup_file_explorer_app();
        app.state = AppState::ShowInputPrompt;
        app.input_buffer = "test".to_string();

        handle_export_input_prompt(&mut app, KeyCode::Char('a'), DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.input_buffer, "testa");
        assert_eq!(app.state, AppState::ShowInputPrompt);

        handle_export_input_prompt(&mut app, KeyCode::Backspace, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.input_buffer, "test");
        assert_eq!(app.state, AppState::ShowInputPrompt);
    }

    #[test]
    fn test_show_confirmation_popup() {
        let mut app = setup_file_explorer_app();
        let message = "Test confirmation".to_string();

        show_confirmation_popup(&mut app, message.clone());

        assert_eq!(app.state, AppState::ShowConfirmationPopup);
        assert_eq!(app.import_export_message, Some(message));
    }

    #[test]
    fn test_show_error_popup() {
        let mut app = setup_file_explorer_app();
        let message = "Test error".to_string();

        show_error_popup(&mut app, message.clone());

        assert_eq!(app.state, AppState::ShowErrorPopup);
        assert_eq!(app.error_message, Some(message.clone()));
        assert_eq!(app.import_export_message, Some(message));
    }

    #[test]
    fn test_handle_file_error() {
        let mut app = setup_file_explorer_app();
        let error = io::Error::new(io::ErrorKind::NotFound, "File not found");

        handle_file_error(&mut app, error);

        assert_eq!(app.state, AppState::ShowErrorPopup);
        assert!(app.error_message.is_some());
        assert!(app.import_export_message.is_some());
        assert!(app.file_content.is_none());
    }

    #[tokio::test]
    async fn test_handle_file_selection() {
        let mut app = setup_file_explorer_app();

        let path = Path::new("/tmp/nonexistent_file.json");
        handle_file_selection(&mut app, path).await.unwrap();
        assert!(app.file_content.is_none());

        let path = Path::new("/tmp");
        handle_file_selection(&mut app, path).await.unwrap();
        assert!(app.file_content.is_none());
    }

    #[tokio::test]
    async fn test_handle_import_enter_key() {
        let mut app = setup_file_explorer_app();

        let result = handle_import_enter_key(&mut app, DatabaseMode::File).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_export_enter_key() {
        let mut app = setup_file_explorer_app();

        let result = handle_export_enter_key(&mut app).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn export_enter_targets_the_folder_the_explorer_is_in() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::write(work.join("notes.txt"), "x").unwrap();
        let mut app = App::new(test_logger_state());
        app.state = AppState::ExportFileExplorerOpen;
        app.export_file_explorer.set_cwd(&work).unwrap();

        let mut targets = Vec::new();
        for name in ["../", "sub", "notes.txt"] {
            let idx = app
                .export_file_explorer
                .files()
                .iter()
                .position(|f| f.name.trim_end_matches('/') == name.trim_end_matches('/'))
                .unwrap();
            app.export_file_explorer.set_cwd(&work).unwrap();
            for _ in 0..idx {
                app.export_file_explorer
                    .handle(ratatui_explorer::Input::Down)
                    .unwrap();
            }
            app.state = AppState::ExportFileExplorerOpen;
            app.selected_file_path = None;
            handle_export_enter_key(&mut app).await.unwrap();
            let prompting = app.state == AppState::ShowInputPrompt;
            targets.push((prompting, app.selected_file_path.clone()));
        }

        assert_eq!(
            targets,
            vec![
                (true, Some(work.clone())),
                (true, Some(work.join("sub"))),
                (true, Some(work.clone())),
            ]
        );
    }

    #[tokio::test]
    async fn test_handle_file_selection_key() {
        let mut app = setup_file_explorer_app();

        let result = handle_file_selection_key(&mut app).await;
        assert!(result.is_ok());
    }

    fn nested_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let deep = root.path().join("a").join("b").join("c");
        std::fs::create_dir_all(&deep).unwrap();
        let deep = deep.canonicalize().unwrap();
        (root, deep)
    }

    #[tokio::test]
    async fn test_handle_export_file_explorer_backspace() {
        let (_root, deep) = nested_dir();
        let mut app = setup_file_explorer_app();
        app.state = AppState::ExportFileExplorerOpen;
        app.import_file_explorer.set_cwd(deep.clone()).unwrap();
        app.export_file_explorer.set_cwd(deep.clone()).unwrap();

        handle_export_file_explorer_input(&mut app, KeyCode::Backspace, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.export_file_explorer.cwd(), deep.parent().unwrap());
        assert_eq!(app.import_file_explorer.cwd(), &deep);
    }

    #[tokio::test]
    async fn test_handle_export_file_explorer_space() {
        let mut app = setup_file_explorer_app();
        app.state = AppState::ExportFileExplorerOpen;

        handle_export_file_explorer_input(&mut app, KeyCode::Char(' '), DatabaseMode::File)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_handle_import_file_explorer_backspace() {
        let (_root, deep) = nested_dir();
        let mut app = setup_file_explorer_app();
        app.import_file_explorer.set_cwd(deep.clone()).unwrap();

        handle_import_file_explorer_input(&mut app, KeyCode::Backspace, DatabaseMode::File)
            .await
            .unwrap();

        assert_eq!(app.import_file_explorer.cwd(), deep.parent().unwrap());
    }

    #[tokio::test]
    async fn test_handle_import_file_explorer_other_key() {
        let mut app = setup_file_explorer_app();

        handle_import_file_explorer_input(&mut app, KeyCode::Down, DatabaseMode::File)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    mod native_paths {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        use kftray_commons::utils::config::{
            import_configs_with_mode,
            read_configs_with_mode,
        };

        use super::*;
        use crate::tui::input::file_explorer::handle_import;

        const CONFIG: &str = r#"[{"alias":"native-path","namespace":"default","service":"api","local_port":18080,"remote_port":80,"protocol":"tcp","workload_type":"service","context":"test"}]"#;

        #[tokio::test]
        async fn import_non_utf8_filename_and_directory() {
            let _db = kftray_commons::test_utils::test_db().await;
            let root = tempfile::tempdir().unwrap();
            let directory = root.path().join(OsStr::from_bytes(b"directory-\xff"));
            std::fs::create_dir(&directory).unwrap();
            let paths = [
                root.path().join(OsStr::from_bytes(b"config-\xff.json")),
                directory.join("config.json"),
            ];
            let mut app = setup_file_explorer_app();

            for (index, path) in paths.iter().enumerate() {
                let json = CONFIG.replace("native-path", &format!("native-path-{index}"));
                std::fs::write(path, json).unwrap();

                handle_import(&mut app, path, DatabaseMode::Memory)
                    .await
                    .unwrap();

                assert_eq!(app.state, AppState::ShowConfirmationPopup);
                assert_eq!(
                    app.import_export_message.as_deref(),
                    Some("Import successful")
                );
                let aliases: Vec<_> = read_configs_with_mode(DatabaseMode::Memory)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|config| config.alias.unwrap())
                    .collect();
                assert_eq!(aliases, [format!("native-path-{index}")]);
            }
        }

        #[tokio::test]
        async fn export_into_non_utf8_directory() {
            let _db = kftray_commons::test_utils::test_db().await;
            import_configs_with_mode(CONFIG.to_string(), DatabaseMode::Memory)
                .await
                .unwrap();
            let root = tempfile::tempdir().unwrap();
            let directory = root.path().join(OsStr::from_bytes(b"directory-\xff"));
            std::fs::create_dir(&directory).unwrap();
            let mut app = setup_file_explorer_app();
            app.state = AppState::ShowInputPrompt;
            app.selected_file_path = Some(directory.clone());
            app.input_buffer = "export.json".to_string();

            handle_export_input_prompt(&mut app, KeyCode::Enter, DatabaseMode::Memory)
                .await
                .unwrap();

            assert_eq!(app.state, AppState::ShowConfirmationPopup);
            assert!(app.input_buffer.is_empty());
            let exported: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(directory.join("export.json")).unwrap(),
            )
            .unwrap();
            let expected: serde_json::Value = serde_json::from_str(CONFIG).unwrap();
            for (key, value) in expected[0].as_object().unwrap() {
                assert_eq!(&exported[0][key], value, "exported field {key}");
            }
        }
    }

    #[cfg(unix)]
    mod unreadable_dir {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        fn app_with_locked_dir_selected(state: AppState) -> Option<(tempfile::TempDir, App)> {
            let root = tempfile::tempdir().unwrap();
            let locked = root.path().join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::create_dir(root.path().join("open")).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read_dir(&locked).is_ok() {
                return None;
            }
            let mut app = App::new(test_logger_state());
            app.state = state;
            app.import_file_explorer.set_cwd(root.path()).unwrap();
            app.export_file_explorer.set_cwd(root.path()).unwrap();
            let idx = app
                .import_file_explorer
                .files()
                .iter()
                .position(|f| f.path.ends_with("locked"))
                .unwrap();
            for _ in 0..idx {
                app.import_file_explorer
                    .handle(ratatui_explorer::Input::Down)
                    .unwrap();
                app.export_file_explorer
                    .handle(ratatui_explorer::Input::Down)
                    .unwrap();
            }
            Some((root, app))
        }

        fn assert_stayed_on_locked_dir(
            app: &App, explorer: &ratatui_explorer::FileExplorer, root: &Path,
        ) {
            std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            assert_eq!(app.state, AppState::ShowErrorPopup);
            assert!(
                app.error_message
                    .as_deref()
                    .is_some_and(|m| m.contains("Permission denied"))
            );
            assert_eq!(explorer.cwd(), root);
            assert!(explorer.current().path.ends_with("locked"));
            assert!(explorer.files().iter().any(|f| f.path.ends_with("open")));
        }

        #[tokio::test]
        async fn import_right_into_unreadable_dir_shows_error() {
            let Some((root, mut app)) =
                app_with_locked_dir_selected(AppState::ImportFileExplorerOpen)
            else {
                return;
            };
            handle_import_file_explorer_input(&mut app, KeyCode::Right, DatabaseMode::File)
                .await
                .unwrap();
            assert_stayed_on_locked_dir(&app, &app.import_file_explorer, root.path());
        }

        #[tokio::test]
        async fn import_enter_into_unreadable_dir_shows_error() {
            let Some((root, mut app)) =
                app_with_locked_dir_selected(AppState::ImportFileExplorerOpen)
            else {
                return;
            };
            handle_import_file_explorer_input(&mut app, KeyCode::Enter, DatabaseMode::File)
                .await
                .unwrap();
            assert_stayed_on_locked_dir(&app, &app.import_file_explorer, root.path());
        }

        #[tokio::test]
        async fn export_right_into_unreadable_dir_shows_error() {
            let Some((root, mut app)) =
                app_with_locked_dir_selected(AppState::ExportFileExplorerOpen)
            else {
                return;
            };
            handle_export_file_explorer_input(&mut app, KeyCode::Right, DatabaseMode::File)
                .await
                .unwrap();
            assert_stayed_on_locked_dir(&app, &app.export_file_explorer, root.path());
        }
    }
}
