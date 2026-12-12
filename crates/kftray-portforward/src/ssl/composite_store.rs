#![cfg(target_os = "linux")]

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use keyring_core::api::{
    CredentialApi,
    CredentialStoreApi,
};
use keyring_core::{
    Credential,
    CredentialPersistence,
    CredentialStore,
    Entry,
    Error,
    Result,
};

pub struct LinuxCompositeStore {
    primary: Arc<CredentialStore>,
    fallback: Option<Arc<CredentialStore>>,
}

impl LinuxCompositeStore {
    pub fn new_store() -> Result<Arc<CredentialStore>> {
        let primary: Arc<CredentialStore> = dbus_secret_service_keyring_store::Store::new()
            .map_err(|e| Error::PlatformFailure(Box::new(e)))?;
        let fallback: Option<Arc<CredentialStore>> = match linux_keyutils_keyring_store::Store::new(
        ) {
            Ok(store) => {
                let store: Arc<CredentialStore> = store;
                Some(store)
            }
            Err(e) => {
                log::warn!(
                    "keyutils fallback unavailable: {e}; legacy keyutils credentials will not be migrated"
                );
                None
            }
        };
        Ok(Arc::new(Self { primary, fallback }))
    }
}

impl CredentialStoreApi for LinuxCompositeStore {
    fn vendor(&self) -> String {
        "kftray-linux-composite (dbus-secret-service primary, keyutils fallback)".into()
    }

    fn id(&self) -> String {
        "kftray-linux-composite".into()
    }

    fn persistence(&self) -> CredentialPersistence {
        self.primary.persistence()
    }

    fn build(
        &self, service: &str, user: &str, modifiers: Option<&HashMap<&str, &str>>,
    ) -> Result<Entry> {
        let primary = self.primary.build(service, user, modifiers)?;
        let fallback = self
            .fallback
            .as_ref()
            .and_then(|f| f.build(service, user, modifiers).ok());
        let cred: Arc<Credential> = Arc::new(CompositeCredential { primary, fallback });
        Ok(Entry::new_with_credential(cred))
    }

    fn search(&self, spec: &HashMap<&str, &str>) -> Result<Vec<Entry>> {
        self.primary.search(spec)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct CompositeCredential {
    primary: Entry,
    fallback: Option<Entry>,
}

impl CredentialApi for CompositeCredential {
    fn set_secret(&self, secret: &[u8]) -> Result<()> {
        self.primary.set_secret(secret)
    }

    fn get_secret(&self) -> Result<Vec<u8>> {
        match self.primary.get_secret() {
            Err(Error::NoEntry) => self.read_fallback_bytes(),
            other => other,
        }
    }

    fn set_password(&self, password: &str) -> Result<()> {
        self.primary.set_password(password)
    }

    fn get_password(&self) -> Result<String> {
        match self.primary.get_password() {
            Err(Error::NoEntry) => self.read_fallback_string(),
            other => other,
        }
    }

    fn delete_credential(&self) -> Result<()> {
        let primary_result = self.primary.delete_credential();
        let fallback_result = self.fallback.as_ref().map(|f| f.delete_credential());
        match (primary_result, fallback_result) {
            (Ok(()), _) => Ok(()),
            (Err(Error::NoEntry), Some(Ok(()))) => Ok(()),
            (Err(e), _) => Err(e),
        }
    }

    fn get_credential(&self) -> Result<Option<Arc<Credential>>> {
        Ok(None)
    }

    fn get_specifiers(&self) -> Option<(String, String)> {
        self.primary.get_specifiers()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl CompositeCredential {
    fn read_fallback_string(&self) -> Result<String> {
        let Some(f) = &self.fallback else {
            return Err(Error::NoEntry);
        };
        let value = f.get_password()?;
        if let Err(e) = self.primary.set_password(&value) {
            log::warn!("keyring migration: copy keyutils → secret-service failed: {e}");
        }
        Ok(value)
    }

    fn read_fallback_bytes(&self) -> Result<Vec<u8>> {
        let Some(f) = &self.fallback else {
            return Err(Error::NoEntry);
        };
        let value = f.get_secret()?;
        if let Err(e) = self.primary.set_secret(&value) {
            log::warn!("keyring migration: copy keyutils → secret-service failed: {e}");
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use keyring_core::mock;

    use super::*;

    fn stores() -> (
        Arc<CredentialStore>,
        Arc<CredentialStore>,
        LinuxCompositeStore,
    ) {
        let primary: Arc<CredentialStore> = mock::Store::new().unwrap();
        let fallback: Arc<CredentialStore> = mock::Store::new().unwrap();
        let composite = LinuxCompositeStore {
            primary: primary.clone(),
            fallback: Some(fallback.clone()),
        };
        (primary, fallback, composite)
    }

    #[test]
    fn a_vault_only_in_keyutils_is_read_and_copied_to_secret_service() {
        let (primary, fallback, composite) = stores();
        fallback
            .build("kftray", "vault", None)
            .unwrap()
            .set_password("legacy")
            .unwrap();
        let entry = composite.build("kftray", "vault", None).unwrap();
        assert_eq!(entry.get_password().unwrap(), "legacy");
        let copied = primary
            .build("kftray", "vault", None)
            .unwrap()
            .get_password();
        assert_eq!(copied.unwrap(), "legacy");
    }

    #[test]
    fn secret_service_wins_over_keyutils() {
        let (primary, fallback, composite) = stores();
        primary
            .build("kftray", "vault", None)
            .unwrap()
            .set_password("new")
            .unwrap();
        fallback
            .build("kftray", "vault", None)
            .unwrap()
            .set_password("old")
            .unwrap();
        let entry = composite.build("kftray", "vault", None).unwrap();
        assert_eq!(entry.get_password().unwrap(), "new");
    }

    #[test]
    fn deleting_a_vault_only_in_keyutils_succeeds_and_removes_it() {
        let (_primary, fallback, composite) = stores();
        let legacy = fallback.build("kftray", "vault", None).unwrap();
        legacy.set_password("legacy").unwrap();
        let entry = composite.build("kftray", "vault", None).unwrap();
        entry.delete_credential().unwrap();
        assert!(matches!(legacy.get_password(), Err(Error::NoEntry)));
    }

    #[test]
    fn a_secret_service_failure_is_not_answered_from_keyutils() {
        let (primary, fallback, composite) = stores();
        let current = primary.build("kftray", "vault", None).unwrap();
        current.set_password("new").unwrap();
        fallback
            .build("kftray", "vault", None)
            .unwrap()
            .set_password("old")
            .unwrap();
        let cred: &mock::Cred = current.as_any().downcast_ref().unwrap();
        cred.set_error(Error::NoStorageAccess(Box::new(std::io::Error::other(
            "locked",
        ))));
        let entry = composite.build("kftray", "vault", None).unwrap();
        assert!(matches!(
            entry.get_password(),
            Err(Error::NoStorageAccess(_))
        ));
        assert_eq!(current.get_password().unwrap(), "new");
    }
}
