//! Local encrypted-file implementation of central storage.

use super::{CredentialRecord, Lease, now_secs, vault};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct FileState {
    accounts: BTreeMap<String, Vec<u8>>,
    leases: BTreeMap<String, FileLeaseOnDisk>,
    enrollments: BTreeMap<String, EnrollmentOnDisk>,
    #[serde(default)]
    pub(super) loans: BTreeMap<String, super::super::loans::Grant>,
    #[serde(default)]
    pub(super) loan_audit: Vec<super::super::loans::AuditEvent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileLeaseOnDisk {
    holder_id: String,
    epoch: i64,
    expires_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EnrollmentOnDisk {
    payload: Vec<u8>,
    expires_at: u64,
    consumed: bool,
}

#[derive(Clone)]
pub struct FileStore {
    pub(super) state: PathBuf,
    pub(super) key: PathBuf,
}

impl FileStore {
    pub(super) fn path(&self) -> PathBuf {
        self.state.join("central-storage.enc")
    }

    pub(super) fn read_state(&self) -> Result<FileState> {
        let path = self.path();
        if !path.exists() {
            return Ok(FileState::default());
        }
        let bytes = vault::private_read(&path)?;
        Ok(serde_json::from_slice(&vault::decrypt_bytes(
            &self.key, &bytes,
        )?)?)
    }

    pub(super) fn write_state(&self, state: &FileState) -> Result<()> {
        std::fs::create_dir_all(&self.state)?;
        let plain = serde_json::to_vec(state)?;
        let encrypted = vault::encrypt_bytes(&self.key, &plain)?;
        crate::store::atomic_write(&self.path(), &encrypted)
    }

    pub(super) fn record_live_session(
        &self,
        _account_id: &str,
        _user_id: &str,
        _alias: &str,
        _device_id: &str,
    ) -> Result<()> {
        Ok(())
    }

    pub(super) fn live_session_count(&self, _account_id: &str, _window: Duration) -> Result<usize> {
        Ok(0)
    }

    pub(super) fn with_lock<T>(&self, f: impl FnOnce(&mut FileState) -> Result<T>) -> Result<T> {
        let _lock = vault::registry_lock(&self.state, "central-storage.lock")?;
        let mut state = self.read_state()?;
        let result = f(&mut state)?;
        self.write_state(&state)?;
        Ok(result)
    }

    pub(super) fn migrate(&self) -> Result<()> {
        std::fs::create_dir_all(&self.state)?;
        if !self.path().exists() {
            self.write_state(&FileState::default())?;
        }
        Ok(())
    }

    pub(super) fn save_account(&self, record: &CredentialRecord) -> Result<()> {
        self.save_account_if_newer(record).map(|_| ())
    }

    pub(super) fn save_account_if_newer(&self, record: &CredentialRecord) -> Result<bool> {
        let _lock = vault::registry_lock(&self.state, "central-storage.lock")?;
        let mut state = self.read_state()?;
        let replace = state.accounts.get(&record.account_id).is_none_or(|bytes| {
            let old = vault::decrypt_bytes(&self.key, bytes)
                .ok()
                .and_then(|plain| serde_json::from_slice::<CredentialRecord>(&plain).ok());
            old.is_none_or(|old| record.revision > old.revision)
        });
        if !replace {
            return Ok(false);
        }
        state.accounts.insert(
            record.account_id.clone(),
            vault::encrypt_bytes(&self.key, &serde_json::to_vec(record)?)?,
        );
        self.write_state(&state)?;
        Ok(true)
    }

    pub(super) fn load_account(&self, account_id: &str) -> Result<Option<CredentialRecord>> {
        let state = self.read_state()?;
        state
            .accounts
            .get(account_id)
            .map(|bytes| {
                Ok(serde_json::from_slice(&vault::decrypt_bytes(
                    &self.key, bytes,
                )?)?)
            })
            .transpose()
    }

    pub(super) fn save_registry(&self, name: &str, payload: &[u8]) -> Result<()> {
        self.with_lock(|state| {
            state.accounts.insert(
                format!("registry:{name}"),
                vault::encrypt_bytes(&self.key, payload)?,
            );
            Ok(())
        })
    }

    pub(super) fn acquire_lease(
        &self,
        account_id: &str,
        holder_id: &str,
        ttl: Duration,
    ) -> Result<Lease> {
        let now = now_secs();
        self.with_lock(|state| {
            let existing = state.leases.get(account_id);
            if existing.is_some_and(|lease| lease.expires_at > now && lease.holder_id != holder_id)
            {
                bail!("refresh lease is held by another instance")
            }
            let epoch = existing.map_or(1, |lease| lease.epoch + 1);
            state.leases.insert(
                account_id.into(),
                FileLeaseOnDisk {
                    holder_id: holder_id.into(),
                    epoch,
                    expires_at: now + ttl.as_secs(),
                },
            );
            Ok(Lease {
                account_id: account_id.into(),
                holder_id: holder_id.into(),
                epoch,
            })
        })
    }

    pub(super) fn renew(&self, lease: &Lease, ttl: Duration) -> Result<bool> {
        let now = now_secs();
        self.with_lock(|state| {
            let Some(current) = state.leases.get_mut(&lease.account_id) else {
                return Ok(false);
            };
            if current.holder_id != lease.holder_id
                || current.epoch != lease.epoch
                || current.expires_at <= now
            {
                return Ok(false);
            }
            current.expires_at = now + ttl.as_secs();
            Ok(true)
        })
    }

    pub(super) fn release_lease(&self, lease: &Lease) -> Result<bool> {
        let _lock = vault::registry_lock(&self.state, "central-storage.lock")?;
        let mut state = self.read_state()?;
        let released = state.leases.get(&lease.account_id).is_some_and(|current| {
            current.holder_id == lease.holder_id && current.epoch == lease.epoch
        });
        if released {
            state
                .leases
                .get_mut(&lease.account_id)
                .expect("lease checked above")
                .expires_at = 0;
            self.write_state(&state)?;
        }
        Ok(released)
    }

    pub(super) fn fenced_write(&self, lease: &Lease, record: &CredentialRecord) -> Result<bool> {
        let now = now_secs();
        let _lock = vault::registry_lock(&self.state, "central-storage.lock")?;
        let mut state = self.read_state()?;
        let Some(current) = state.leases.get(&lease.account_id) else {
            return Ok(false);
        };
        if current.holder_id != lease.holder_id
            || current.epoch != lease.epoch
            || current.expires_at <= now
        {
            return Ok(false);
        }
        if lease.account_id != record.account_id {
            bail!("lease account does not match credential account")
        }
        let replace = state.accounts.get(&record.account_id).is_none_or(|bytes| {
            let old = vault::decrypt_bytes(&self.key, bytes)
                .ok()
                .and_then(|plain| serde_json::from_slice::<CredentialRecord>(&plain).ok());
            old.is_none_or(|old| record.revision > old.revision)
        });
        if !replace {
            return Ok(state
                .accounts
                .get(&record.account_id)
                .and_then(|bytes| vault::decrypt_bytes(&self.key, bytes).ok())
                .and_then(|plain| serde_json::from_slice::<CredentialRecord>(&plain).ok())
                .is_some_and(|old| old.revision == record.revision && old.vault == record.vault));
        }
        state.accounts.insert(
            record.account_id.clone(),
            vault::encrypt_bytes(&self.key, &serde_json::to_vec(record)?)?,
        );
        self.write_state(&state)?;
        Ok(true)
    }

    pub(super) fn create_enrollment(
        &self,
        challenge: &str,
        payload: &[u8],
        ttl: Duration,
    ) -> Result<()> {
        let hash = vault::digest(challenge.as_bytes());
        self.with_lock(|state| {
            state.enrollments.insert(
                hash,
                EnrollmentOnDisk {
                    payload: vault::encrypt_bytes(&self.key, payload)?,
                    expires_at: now_secs() + ttl.as_secs(),
                    consumed: false,
                },
            );
            Ok(())
        })
    }

    pub(super) fn consume_enrollment(&self, challenge: &str) -> Result<Option<Vec<u8>>> {
        let hash = vault::digest(challenge.as_bytes());
        self.with_lock(|state| {
            let Some(entry) = state.enrollments.get_mut(&hash) else {
                return Ok(None);
            };
            if entry.consumed || entry.expires_at <= now_secs() {
                return Ok(None);
            }
            entry.consumed = true;
            Ok(Some(vault::decrypt_bytes(&self.key, &entry.payload)?))
        })
    }
}
