use std::fs::File;
use std::io::Write;
use std::path::Path;

use serde_json::json;

use crate::utils::config_dir::{
    create_config_dir,
    get_expose_deployment_manifest_path,
    get_expose_ingress_manifest_path,
    get_expose_service_manifest_path,
    get_pod_manifest_path,
    get_proxy_deployment_manifest_path,
};

/// Default proxy deployment manifest template (Deployment-based)
/// Placeholders: {hashed_name}, {config_id}, {local_port}, {remote_port},
/// {remote_address}, {protocol}
const DEFAULT_PROXY_DEPLOYMENT: &str = r#"{
  "apiVersion": "apps/v1",
  "kind": "Deployment",
  "metadata": {
    "name": "{hashed_name}",
    "labels": {
      "app": "{hashed_name}",
      "config_id": "{config_id}"
    }
  },
  "spec": {
    "replicas": 1,
    "selector": {
      "matchLabels": {
        "app": "{hashed_name}",
        "config_id": "{config_id}"
      }
    },
    "template": {
      "metadata": {
        "labels": {
          "app": "{hashed_name}",
          "config_id": "{config_id}"
        }
      },
      "spec": {
        "terminationGracePeriodSeconds": 10,
        "containers": [{
          "name": "{hashed_name}",
          "image": "ghcr.io/hcavarsan/kftray-server:latest",
          "env": [
            {"name": "LOCAL_PORT", "value": "{local_port}"},
            {"name": "REMOTE_PORT", "value": "{remote_port}"},
            {"name": "REMOTE_ADDRESS", "value": "{remote_address}"},
            {"name": "PROXY_TYPE", "value": "{protocol}"},
            {"name": "RUST_LOG", "value": "DEBUG"}
          ],
          "resources": {
            "limits": {"cpu": "100m", "memory": "200Mi"},
            "requests": {"cpu": "100m", "memory": "100Mi"}
          }
        }]
      }
    }
  }
}"#;

/// Body of [`DEFAULT_PROXY_DEPLOYMENT`] before `terminationGracePeriodSeconds`
/// was added. Kept so an existing install's unmodified manifest is not
/// reported as customized, and so `db::init` can migrate it forward.
const PREVIOUS_DEFAULT_PROXY_DEPLOYMENT: &str = r#"{
  "apiVersion": "apps/v1",
  "kind": "Deployment",
  "metadata": {
    "name": "{hashed_name}",
    "labels": {
      "app": "{hashed_name}",
      "config_id": "{config_id}"
    }
  },
  "spec": {
    "replicas": 1,
    "selector": {
      "matchLabels": {
        "app": "{hashed_name}",
        "config_id": "{config_id}"
      }
    },
    "template": {
      "metadata": {
        "labels": {
          "app": "{hashed_name}",
          "config_id": "{config_id}"
        }
      },
      "spec": {
        "containers": [{
          "name": "{hashed_name}",
          "image": "ghcr.io/hcavarsan/kftray-server:latest",
          "env": [
            {"name": "LOCAL_PORT", "value": "{local_port}"},
            {"name": "REMOTE_PORT", "value": "{remote_port}"},
            {"name": "REMOTE_ADDRESS", "value": "{remote_address}"},
            {"name": "PROXY_TYPE", "value": "{protocol}"},
            {"name": "RUST_LOG", "value": "DEBUG"}
          ],
          "resources": {
            "limits": {"cpu": "100m", "memory": "200Mi"},
            "requests": {"cpu": "100m", "memory": "100Mi"}
          }
        }]
      }
    }
  }
}"#;

/// Default expose deployment manifest template
/// Placeholders: {deployment_name}, {namespace}, {config_id}, {local_port}
const DEFAULT_EXPOSE_DEPLOYMENT: &str = r#"{
  "apiVersion": "apps/v1",
  "kind": "Deployment",
  "metadata": {
    "name": "{deployment_name}",
    "namespace": "{namespace}",
    "labels": {
      "app": "kftray-expose",
      "config_id": "{config_id}"
    }
  },
  "spec": {
    "replicas": 1,
    "selector": {
      "matchLabels": {
        "app": "kftray-expose",
        "config_id": "{config_id}"
      }
    },
    "template": {
      "metadata": {
        "labels": {
          "app": "kftray-expose",
          "config_id": "{config_id}"
        }
      },
      "spec": {
        "terminationGracePeriodSeconds": 10,
        "containers": [{
          "name": "kftray-server",
          "image": "ghcr.io/hcavarsan/kftray-server:latest",
          "env": [
            {"name": "PROXY_TYPE", "value": "reverse_http"},
            {"name": "HTTP_PORT", "value": "8080"},
            {"name": "WEBSOCKET_PORT", "value": "9999"},
            {"name": "REMOTE_ADDRESS", "value": "localhost"},
            {"name": "REMOTE_PORT", "value": "{local_port}"},
            {"name": "LOCAL_PORT", "value": "{local_port}"},
            {"name": "RUST_LOG", "value": "DEBUG"}
          ],
          "ports": [
            {"containerPort": 8080, "name": "http"},
            {"containerPort": 9999, "name": "websocket"}
          ]
        }]
      }
    }
  }
}"#;

/// Body of [`DEFAULT_EXPOSE_DEPLOYMENT`] before `terminationGracePeriodSeconds`
/// was added. Kept so an existing install's unmodified manifest is not
/// reported as customized, and so `db::init` can migrate it forward.
const PREVIOUS_DEFAULT_EXPOSE_DEPLOYMENT: &str = r#"{
  "apiVersion": "apps/v1",
  "kind": "Deployment",
  "metadata": {
    "name": "{deployment_name}",
    "namespace": "{namespace}",
    "labels": {
      "app": "kftray-expose",
      "config_id": "{config_id}"
    }
  },
  "spec": {
    "replicas": 1,
    "selector": {
      "matchLabels": {
        "app": "kftray-expose",
        "config_id": "{config_id}"
      }
    },
    "template": {
      "metadata": {
        "labels": {
          "app": "kftray-expose",
          "config_id": "{config_id}"
        }
      },
      "spec": {
        "containers": [{
          "name": "kftray-server",
          "image": "ghcr.io/hcavarsan/kftray-server:latest",
          "env": [
            {"name": "PROXY_TYPE", "value": "reverse_http"},
            {"name": "HTTP_PORT", "value": "8080"},
            {"name": "WEBSOCKET_PORT", "value": "9999"},
            {"name": "REMOTE_ADDRESS", "value": "localhost"},
            {"name": "REMOTE_PORT", "value": "{local_port}"},
            {"name": "LOCAL_PORT", "value": "{local_port}"},
            {"name": "RUST_LOG", "value": "DEBUG"}
          ],
          "ports": [
            {"containerPort": 8080, "name": "http"},
            {"containerPort": 9999, "name": "websocket"}
          ]
        }]
      }
    }
  }
}"#;

/// Default expose service manifest template
/// Placeholders: {service_name}, {namespace}, {config_id}, {local_port}
const DEFAULT_EXPOSE_SERVICE: &str = r#"{
  "apiVersion": "v1",
  "kind": "Service",
  "metadata": {
    "name": "{service_name}",
    "namespace": "{namespace}",
    "labels": {
      "app": "kftray-expose",
      "config_id": "{config_id}"
    }
  },
  "spec": {
    "type": "ClusterIP",
    "selector": {
      "app": "kftray-expose",
      "config_id": "{config_id}"
    },
    "ports": [
      {
        "name": "http",
        "port": {local_port},
        "targetPort": 8080,
        "protocol": "TCP"
      },
      {
        "name": "websocket",
        "port": 9999,
        "targetPort": 9999,
        "protocol": "TCP"
      }
    ]
  }
}"#;

/// Default expose ingress manifest template
/// Placeholders: {ingress_name}, {namespace}, {config_id}, {annotations},
/// {ingress_class_name}, {tls}, {domain}, {service_name}, {local_port}
const DEFAULT_EXPOSE_INGRESS: &str = r#"{
  "apiVersion": "networking.k8s.io/v1",
  "kind": "Ingress",
  "metadata": {
    "name": "{ingress_name}",
    "namespace": "{namespace}",
    "labels": {
      "app": "kftray-expose",
      "config_id": "{config_id}"
    }{annotations}
  },
  "spec": {
    {ingress_class_name}
    {tls}
    "rules": [{
      "host": "{domain}",
      "http": {
        "paths": [{
          "path": "/",
          "pathType": "Prefix",
          "backend": {
            "service": {
              "name": "{service_name}",
              "port": {"number": {local_port}}
            }
          }
        }]
      }
    }]
  }
}"#;

fn manifest_file_exists(path: &Path) -> bool {
    path.exists()
}

/// Default proxy pod manifest (legacy, Pod-based)
/// Placeholders: {hashed_name}, {config_id}, {local_port}, {remote_port},
/// {remote_address}, {protocol}
pub fn default_pod_manifest() -> serde_json::Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "{hashed_name}",
            "labels": {
                "app": "{hashed_name}",
                "config_id": "{config_id}"
            }
        },
        "spec": {
            "terminationGracePeriodSeconds": 10,
            "containers": [{
                "name": "{hashed_name}",
                "image": "ghcr.io/hcavarsan/kftray-server:latest",
                "env": [
                    {"name": "LOCAL_PORT", "value": "{local_port}"},
                    {"name": "REMOTE_PORT", "value": "{remote_port}"},
                    {"name": "REMOTE_ADDRESS", "value": "{remote_address}"},
                    {"name": "PROXY_TYPE", "value": "{protocol}"},
                    {"name": "RUST_LOG", "value": "DEBUG"},
                ],
                "resources": {
                    "limits": {
                        "cpu": "100m",
                        "memory": "200Mi"
                    },
                    "requests": {
                        "cpu": "100m",
                        "memory": "100Mi"
                    }
                }
            }],
        }
    })
}

/// Body of [`default_pod_manifest`] before `terminationGracePeriodSeconds` was
/// added. Kept so an existing install's unmodified manifest is not reported
/// as customized, and so `db::init` can migrate it forward.
fn previous_default_pod_manifest() -> serde_json::Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "{hashed_name}",
            "labels": {
                "app": "{hashed_name}",
                "config_id": "{config_id}"
            }
        },
        "spec": {
            "containers": [{
                "name": "{hashed_name}",
                "image": "ghcr.io/hcavarsan/kftray-server:latest",
                "env": [
                    {"name": "LOCAL_PORT", "value": "{local_port}"},
                    {"name": "REMOTE_PORT", "value": "{remote_port}"},
                    {"name": "REMOTE_ADDRESS", "value": "{remote_address}"},
                    {"name": "PROXY_TYPE", "value": "{protocol}"},
                    {"name": "RUST_LOG", "value": "DEBUG"},
                ],
                "resources": {
                    "limits": {
                        "cpu": "100m",
                        "memory": "200Mi"
                    },
                    "requests": {
                        "cpu": "100m",
                        "memory": "100Mi"
                    }
                }
            }],
        }
    })
}

/// Reports whether the on-disk Pod manifest differs from
/// [`default_pod_manifest`]. A missing manifest is not customized; an
/// unreadable or malformed one is treated as customized so a user's file is
/// never bypassed.
pub fn pod_manifest_is_customized() -> bool {
    let Ok(path) = get_pod_manifest_path() else {
        return true;
    };
    manifest_is_customized(
        &path,
        &[&default_pod_manifest(), &previous_default_pod_manifest()],
    )
}

/// Reports whether the on-disk Deployment manifest differs from the default.
///
/// The two manifests are edited separately, so a default Pod template says
/// nothing about the Deployment actually being applied.
pub fn deployment_manifest_is_customized() -> bool {
    let Ok(path) = get_proxy_deployment_manifest_path() else {
        return true;
    };
    let Ok(default) = serde_json::from_str::<serde_json::Value>(DEFAULT_PROXY_DEPLOYMENT) else {
        return true;
    };
    let Ok(previous) = serde_json::from_str::<serde_json::Value>(PREVIOUS_DEFAULT_PROXY_DEPLOYMENT)
    else {
        return true;
    };
    manifest_is_customized(&path, &[&default, &previous])
}

/// Rewrites an on-disk manifest that still matches a superseded default body
/// with the current default, so an upgrading install picks up new fields
/// (e.g. `terminationGracePeriodSeconds`) without ever having "customized"
/// the file itself.
pub fn migrate_pod_manifest_if_previous_default() -> std::io::Result<()> {
    let path = get_pod_manifest_path().map_err(std::io::Error::other)?;
    if !manifest_matches(&path, &previous_default_pod_manifest()) {
        return Ok(());
    }
    let manifest_json = serde_json::to_string_pretty(&default_pod_manifest())?;
    crate::utils::config_dir::write_file_durably(&path, manifest_json.as_bytes())
}

pub fn migrate_proxy_deployment_manifest_if_previous_default() -> std::io::Result<()> {
    let path = get_proxy_deployment_manifest_path().map_err(std::io::Error::other)?;
    let Ok(previous) = serde_json::from_str::<serde_json::Value>(PREVIOUS_DEFAULT_PROXY_DEPLOYMENT)
    else {
        return Ok(());
    };
    if !manifest_matches(&path, &previous) {
        return Ok(());
    }
    crate::utils::config_dir::write_file_durably(&path, DEFAULT_PROXY_DEPLOYMENT.as_bytes())
}

pub fn migrate_expose_deployment_manifest_if_previous_default() -> std::io::Result<()> {
    let path = get_expose_deployment_manifest_path().map_err(std::io::Error::other)?;
    let Ok(previous) =
        serde_json::from_str::<serde_json::Value>(PREVIOUS_DEFAULT_EXPOSE_DEPLOYMENT)
    else {
        return Ok(());
    };
    if !manifest_matches(&path, &previous) {
        return Ok(());
    }
    crate::utils::config_dir::write_file_durably(&path, DEFAULT_EXPOSE_DEPLOYMENT.as_bytes())
}

fn manifest_matches(path: &std::path::Path, expected: &serde_json::Value) -> bool {
    match std::fs::read_to_string(path) {
        Ok(contents) => matches!(
            serde_json::from_str::<serde_json::Value>(&contents),
            Ok(value) if &value == expected
        ),
        Err(_) => false,
    }
}

fn manifest_is_customized(path: &std::path::Path, defaults: &[&serde_json::Value]) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
        Ok(_) => {}
    }
    match std::fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str::<serde_json::Value>(&contents) {
            Ok(manifest) => !defaults.contains(&&manifest),
            Err(_) => true,
        },
        Err(_) => true,
    }
}

pub fn pod_manifest_template() -> Result<String, String> {
    let path = get_pod_manifest_path()?;
    read_template_or_default(&path, || {
        serde_json::to_string_pretty(&default_pod_manifest()).map_err(|e| e.to_string())
    })
}

pub fn proxy_deployment_manifest_template() -> Result<String, String> {
    let path = get_proxy_deployment_manifest_path()?;
    read_template_or_default(&path, || Ok(DEFAULT_PROXY_DEPLOYMENT.to_owned()))
}

fn read_template_or_default(
    path: &Path, default: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => default(),
        Err(error) => Err(format!("Failed to read {}: {error}", path.display())),
    }
}

pub fn create_proxy_deployment_manifest() -> Result<(), Box<dyn std::error::Error>> {
    create_config_dir()?;
    let manifest_path = get_proxy_deployment_manifest_path()?;

    let mut file = File::create(manifest_path)?;
    file.write_all(DEFAULT_PROXY_DEPLOYMENT.as_bytes())?;

    Ok(())
}

pub fn create_expose_deployment_manifest() -> Result<(), Box<dyn std::error::Error>> {
    create_config_dir()?;
    let manifest_path = get_expose_deployment_manifest_path()?;

    let mut file = File::create(manifest_path)?;
    file.write_all(DEFAULT_EXPOSE_DEPLOYMENT.as_bytes())?;

    Ok(())
}

pub fn create_expose_service_manifest() -> Result<(), Box<dyn std::error::Error>> {
    create_config_dir()?;
    let manifest_path = get_expose_service_manifest_path()?;

    let mut file = File::create(manifest_path)?;
    file.write_all(DEFAULT_EXPOSE_SERVICE.as_bytes())?;

    Ok(())
}

pub fn create_expose_ingress_manifest() -> Result<(), Box<dyn std::error::Error>> {
    create_config_dir()?;
    let manifest_path = get_expose_ingress_manifest_path()?;

    let mut file = File::create(manifest_path)?;
    file.write_all(DEFAULT_EXPOSE_INGRESS.as_bytes())?;

    Ok(())
}

pub fn proxy_deployment_manifest_exists() -> bool {
    match get_proxy_deployment_manifest_path() {
        Ok(path) => manifest_file_exists(&path),
        Err(_) => false,
    }
}

pub fn expose_deployment_manifest_exists() -> bool {
    match get_expose_deployment_manifest_path() {
        Ok(path) => manifest_file_exists(&path),
        Err(_) => false,
    }
}

pub fn expose_service_manifest_exists() -> bool {
    match get_expose_service_manifest_path() {
        Ok(path) => manifest_file_exists(&path),
        Err(_) => false,
    }
}

pub fn expose_ingress_manifest_exists() -> bool {
    match get_expose_ingress_manifest_path() {
        Ok(path) => manifest_file_exists(&path),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::test_utils::EnvVarGuard;
    use crate::utils::config_dir::{
        get_expose_deployment_manifest_path,
        get_pod_manifest_path,
        get_proxy_deployment_manifest_path,
    };

    #[test]
    fn a_manifest_equal_to_the_previous_default_is_not_customized_and_gets_migrated() {
        let _guard_xdg = EnvVarGuard::remove("XDG_CONFIG_HOME");
        let _guard_home = EnvVarGuard::remove("HOME");

        let temp_dir = tempdir().unwrap();
        let _guard_config = EnvVarGuard::set("KFTRAY_CONFIG", temp_dir.path().to_str().unwrap());
        create_config_dir().unwrap();

        let pod_path = get_pod_manifest_path().unwrap();
        std::fs::write(
            &pod_path,
            serde_json::to_string_pretty(&previous_default_pod_manifest()).unwrap(),
        )
        .unwrap();

        let deployment_path = get_proxy_deployment_manifest_path().unwrap();
        std::fs::write(&deployment_path, PREVIOUS_DEFAULT_PROXY_DEPLOYMENT).unwrap();

        let expose_deployment_path = get_expose_deployment_manifest_path().unwrap();
        std::fs::write(&expose_deployment_path, PREVIOUS_DEFAULT_EXPOSE_DEPLOYMENT).unwrap();

        assert!(
            !pod_manifest_is_customized(),
            "a Pod manifest equal to the previous default must not be reported as customized"
        );
        assert!(
            !deployment_manifest_is_customized(),
            "a Deployment manifest equal to the previous default must not be reported as \
             customized"
        );

        migrate_pod_manifest_if_previous_default().unwrap();
        migrate_proxy_deployment_manifest_if_previous_default().unwrap();
        migrate_expose_deployment_manifest_if_previous_default().unwrap();

        let migrated_pod: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pod_path).unwrap()).unwrap();
        assert_eq!(
            migrated_pod,
            default_pod_manifest(),
            "init's migration must rewrite the Pod manifest to the current default"
        );

        let migrated_deployment: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&deployment_path).unwrap()).unwrap();
        assert_eq!(
            migrated_deployment,
            serde_json::from_str::<serde_json::Value>(DEFAULT_PROXY_DEPLOYMENT).unwrap(),
            "init's migration must rewrite the Deployment manifest to the current default"
        );

        let migrated_expose_deployment: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&expose_deployment_path).unwrap())
                .unwrap();
        assert_eq!(
            migrated_expose_deployment,
            serde_json::from_str::<serde_json::Value>(DEFAULT_EXPOSE_DEPLOYMENT).unwrap(),
            "init's migration must rewrite the expose Deployment manifest to the current default"
        );

        assert!(!pod_manifest_is_customized());
        assert!(!deployment_manifest_is_customized());
    }

    #[test]
    fn a_customized_manifest_is_reported_and_survives_the_startup_migration() {
        let _guard_xdg = EnvVarGuard::remove("XDG_CONFIG_HOME");
        let _guard_home = EnvVarGuard::remove("HOME");

        let temp_dir = tempdir().unwrap();
        let _guard_config = EnvVarGuard::set("KFTRAY_CONFIG", temp_dir.path().to_str().unwrap());
        create_config_dir().unwrap();

        let mut pod = previous_default_pod_manifest();
        pod["spec"]["nodeSelector"] = json!({"pool": "relay"});
        let pod = serde_json::to_string_pretty(&pod).unwrap();
        let proxy =
            PREVIOUS_DEFAULT_PROXY_DEPLOYMENT.replace(r#""replicas": 1"#, r#""replicas": 2"#);
        let expose =
            PREVIOUS_DEFAULT_EXPOSE_DEPLOYMENT.replace(r#""replicas": 1"#, r#""replicas": 2"#);
        assert_ne!(proxy, PREVIOUS_DEFAULT_PROXY_DEPLOYMENT);
        assert_ne!(expose, PREVIOUS_DEFAULT_EXPOSE_DEPLOYMENT);

        let pod_path = get_pod_manifest_path().unwrap();
        let proxy_path = get_proxy_deployment_manifest_path().unwrap();
        let expose_path = get_expose_deployment_manifest_path().unwrap();
        std::fs::write(&pod_path, &pod).unwrap();
        std::fs::write(&proxy_path, &proxy).unwrap();
        std::fs::write(&expose_path, &expose).unwrap();

        assert!(pod_manifest_is_customized());
        assert!(deployment_manifest_is_customized());

        migrate_pod_manifest_if_previous_default().unwrap();
        migrate_proxy_deployment_manifest_if_previous_default().unwrap();
        migrate_expose_deployment_manifest_if_previous_default().unwrap();

        assert_eq!(std::fs::read_to_string(&pod_path).unwrap(), pod);
        assert_eq!(std::fs::read_to_string(&proxy_path).unwrap(), proxy);
        assert_eq!(std::fs::read_to_string(&expose_path).unwrap(), expose);
        assert!(pod_manifest_is_customized());
        assert!(deployment_manifest_is_customized());

        std::fs::write(&pod_path, "{").unwrap();
        assert!(pod_manifest_is_customized());
        std::fs::remove_file(&pod_path).unwrap();
        assert!(!pod_manifest_is_customized());
    }
}
