use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, PoisonError, RwLock,
    },
};

use anyhow::{bail, Context, Result};
use tokio::sync::Mutex;

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

pub type SharedPersona = Arc<RwLock<String>>;

/// Persists the persona file and shares the effective prompt with AI requests.
#[derive(Clone)]
pub struct PersonaStore {
    path: PathBuf,
    contents: SharedPersona,
    mutation_lock: Arc<Mutex<()>>,
}

impl PersonaStore {
    pub fn new(path: impl Into<PathBuf>, contents: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            contents: Arc::new(RwLock::new(contents.into())),
            mutation_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn shared_contents(&self) -> SharedPersona {
        Arc::clone(&self.contents)
    }

    pub fn contents(&self) -> String {
        self.contents
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub async fn save(&self, persona: &str) -> Result<()> {
        let persona = persona.trim();
        if persona.is_empty() {
            bail!("角色設定不能為空白；若要清除，請使用 delete");
        }

        let _guard = self.mutation_lock.lock().await;
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!("failed to create persona directory {}", parent.display())
            })?;
        }

        let stored_persona = format!("{persona}\n");
        let temporary_path = temporary_path(&self.path);
        if let Err(error) = tokio::fs::write(&temporary_path, &stored_persona).await {
            return Err(error).with_context(|| {
                format!(
                    "failed to write temporary persona file {}",
                    temporary_path.display()
                )
            });
        }
        if let Err(error) = tokio::fs::rename(&temporary_path, &self.path).await {
            let _ = tokio::fs::remove_file(&temporary_path).await;
            return Err(error)
                .with_context(|| format!("failed to save persona file {}", self.path.display()));
        }

        *self
            .contents
            .write()
            .unwrap_or_else(PoisonError::into_inner) = persona.to_owned();
        Ok(())
    }

    /// Removes the file and clears the live prompt. Returns whether a file existed.
    pub async fn delete(&self) -> Result<bool> {
        let _guard = self.mutation_lock.lock().await;
        let existed = match tokio::fs::remove_file(&self.path).await {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to delete persona file {}", self.path.display())
                });
            }
        };

        self.contents
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        Ok(existed)
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "persona.md".into());
    let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), id))
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEST_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

    fn test_path() -> PathBuf {
        let id = NEXT_TEST_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join("opencode")
            .join(format!(
                "discord-roleplay-bot-persona-test-{}-{id}",
                std::process::id()
            ))
            .join("persona.md")
    }

    #[tokio::test]
    async fn crud_updates_the_file_and_shared_live_persona() {
        let path = test_path();
        let store = PersonaStore::new(&path, "");
        let shared = store.shared_contents();
        assert_eq!(store.contents(), "");

        store.save("  # 新角色\n\n使用正體中文。  ").await.unwrap();
        assert_eq!(store.contents(), "# 新角色\n\n使用正體中文。");
        assert_eq!(
            shared.read().unwrap().as_str(),
            "# 新角色\n\n使用正體中文。"
        );
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "# 新角色\n\n使用正體中文。\n"
        );

        store.save("# 更新後的角色").await.unwrap();
        assert_eq!(store.contents(), "# 更新後的角色");
        assert!(store.delete().await.unwrap());
        assert!(!store.delete().await.unwrap());
        assert_eq!(store.contents(), "");
        assert!(shared.read().unwrap().is_empty());
        assert!(!path.exists());

        tokio::fs::remove_dir_all(path.parent().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn blank_persona_does_not_replace_existing_content() {
        let path = test_path();
        let store = PersonaStore::new(&path, "");
        store.save("# 原角色").await.unwrap();

        let error = store.save(" \n ").await.unwrap_err();
        assert!(error.to_string().contains("不能為空白"));
        assert_eq!(store.contents(), "# 原角色");
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "# 原角色\n"
        );

        tokio::fs::remove_dir_all(path.parent().unwrap())
            .await
            .unwrap();
    }
}
