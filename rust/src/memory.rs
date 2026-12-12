use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, PoisonError,
    },
};

use anyhow::{anyhow, Context, Result};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard as OwnedAsyncMutexGuard};

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);
const MEMORY_HEADER_PREFIX: &str = "<!-- discord-user-id: ";

pub struct UserMemoryStore {
    directory: PathBuf,
    locks: Mutex<HashMap<u64, Arc<AsyncMutex<()>>>>,
    path_lock: AsyncMutex<()>,
}

impl UserMemoryStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            locks: Mutex::new(HashMap::new()),
            path_lock: AsyncMutex::new(()),
        }
    }

    pub async fn load(&self, user_id: u64, username: &str) -> Result<String> {
        // Coordinate filename collision checks and renames across different user IDs.
        let _path_guard = self.path_lock.lock().await;
        let expected_path = self.path(username);
        match read_memory_file(&expected_path).await? {
            MemoryFile::Present { owner, memory } if owner == user_id => return Ok(memory),
            MemoryFile::Present { .. } => {
                // Another account owns this username file. Still look for this ID under a
                // previous username or a collision-safe filename.
                return Ok(self
                    .find_by_user_id(user_id)
                    .await?
                    .map(|(_, memory)| memory)
                    .unwrap_or_default());
            }
            MemoryFile::Missing => {}
        }

        let Some((previous_path, memory)) = self.find_by_user_id(user_id).await? else {
            return Ok(String::new());
        };

        // Follow username changes when the desired path is free. If renaming fails, the old
        // file is still valid and can be used without losing or exposing the memory.
        if let Err(error) = tokio::fs::rename(&previous_path, &expected_path).await {
            tracing::warn!(
                error = ?error,
                user_id,
                "failed to rename user memory after username change"
            );
        }
        Ok(memory)
    }

    pub async fn lock(&self, user_id: u64) -> OwnedAsyncMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(
                locks
                    .entry(user_id)
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        lock.lock_owned().await
    }

    pub async fn save(&self, user_id: u64, username: &str, memory: &str) -> Result<()> {
        let _path_guard = self.path_lock.lock().await;
        self.create_private_directory().await?;
        let expected_path = self.path(username);
        let existing = self.find_by_user_id(user_id).await?;
        let path = match read_memory_file(&expected_path).await? {
            MemoryFile::Present { owner, .. } if owner == user_id => expected_path,
            MemoryFile::Present { .. } => existing
                .map(|(path, _)| path)
                .unwrap_or_else(|| self.collision_path(user_id, username)),
            MemoryFile::Missing => {
                if let Some((previous_path, _)) = existing {
                    tokio::fs::rename(&previous_path, &expected_path)
                        .await
                        .with_context(|| {
                            format!(
                                "failed to rename user memory to {}",
                                expected_path.display()
                            )
                        })?;
                }
                expected_path
            }
        };

        let temporary_path = self.temporary_path(&path);
        let stored_memory = stored_memory(user_id, memory);
        write_private_file(&temporary_path, &stored_memory)
            .await
            .with_context(|| {
                format!(
                    "failed to write temporary user memory {}",
                    temporary_path.display()
                )
            })?;

        if let Err(error) = tokio::fs::rename(&temporary_path, &path).await {
            let _ = tokio::fs::remove_file(&temporary_path).await;
            return Err(error)
                .with_context(|| format!("failed to save user memory {}", path.display()));
        }

        Ok(())
    }

    async fn find_by_user_id(&self, user_id: u64) -> Result<Option<(PathBuf, String)>> {
        let mut entries = match tokio::fs::read_dir(&self.directory).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to read user memory directory {}",
                        self.directory.display()
                    )
                });
            }
        };

        while let Some(entry) = entries.next_entry().await.with_context(|| {
            format!(
                "failed to read an entry in user memory directory {}",
                self.directory.display()
            )
        })? {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
                continue;
            }

            let Ok(stored) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            let Ok((owner, memory)) = parse_stored_memory(&stored) else {
                // A malformed file for another user must not prevent everyone else's notes
                // from loading. Malformation at this user's expected path is reported by load.
                continue;
            };
            if owner == user_id {
                return Ok(Some((path, memory.to_owned())));
            }
        }

        Ok(None)
    }

    async fn create_private_directory(&self) -> Result<()> {
        tokio::fs::create_dir_all(&self.directory)
            .await
            .with_context(|| {
                format!(
                    "failed to create user memory directory {}",
                    self.directory.display()
                )
            })?;

        #[cfg(unix)]
        tokio::fs::set_permissions(&self.directory, std::fs::Permissions::from_mode(0o700))
            .await
            .with_context(|| {
                format!(
                    "failed to protect user memory directory {}",
                    self.directory.display()
                )
            })?;

        Ok(())
    }

    fn path(&self, username: &str) -> PathBuf {
        self.directory
            .join(format!("{}.md", safe_file_stem(username)))
    }

    fn collision_path(&self, user_id: u64, username: &str) -> PathBuf {
        self.directory
            .join(format!("{}-{user_id}.md", safe_file_stem(username)))
    }

    fn temporary_path(&self, path: &Path) -> PathBuf {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("user.md");
        let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        self.directory
            .join(format!(".{file_name}.{}.{}.tmp", std::process::id(), id))
    }
}

impl Default for UserMemoryStore {
    fn default() -> Self {
        Self::new("memory/user")
    }
}

enum MemoryFile {
    Missing,
    Present { owner: u64, memory: String },
}

async fn read_memory_file(path: &Path) -> Result<MemoryFile> {
    match tokio::fs::read_to_string(path).await {
        Ok(stored) => {
            let (owner, memory) = parse_stored_memory(&stored)
                .with_context(|| format!("invalid user memory file {}", path.display()))?;
            Ok(MemoryFile::Present {
                owner,
                memory: memory.to_owned(),
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(MemoryFile::Missing),
        Err(error) => {
            Err(error).with_context(|| format!("failed to read user memory {}", path.display()))
        }
    }
}

fn stored_memory(user_id: u64, memory: &str) -> String {
    format!("{MEMORY_HEADER_PREFIX}{user_id} -->\n{}\n", memory.trim())
}

fn parse_stored_memory(stored: &str) -> Result<(u64, &str)> {
    let (header, memory) = stored
        .split_once('\n')
        .ok_or_else(|| anyhow!("user memory is missing its owner header"))?;
    let user_id = header
        .strip_prefix(MEMORY_HEADER_PREFIX)
        .and_then(|suffix| suffix.strip_suffix(" -->"))
        .ok_or_else(|| anyhow!("user memory has an invalid owner header"))?
        .parse()
        .context("user memory has an invalid Discord user ID")?;
    Ok((user_id, memory))
}

async fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);

    #[cfg(unix)]
    options.mode(0o600);

    let mut file = options.open(path).await?;
    file.write_all(contents.as_bytes()).await?;
    Ok(())
}

fn safe_file_stem(username: &str) -> String {
    let stem = username
        .trim()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();

    if stem.is_empty() || stem.chars().all(|character| character == '.') {
        "unknown".to_owned()
    } else {
        stem
    }
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEST_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

    fn test_directory() -> PathBuf {
        let id = NEXT_TEST_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join("opencode").join(format!(
            "discord-roleplay-bot-memory-test-{}-{id}",
            std::process::id()
        ))
    }

    #[test]
    fn regular_usernames_map_to_markdown_files_in_memory_directory() {
        let store = UserMemoryStore::new("memory/user");
        assert_eq!(
            store.path("young.tw"),
            PathBuf::from("memory/user/young.tw.md")
        );
        assert_eq!(
            store.path("小悠_01"),
            PathBuf::from("memory/user/小悠_01.md")
        );
    }

    #[test]
    fn usernames_cannot_escape_memory_directory() {
        let store = UserMemoryStore::new("memory/user");
        for username in ["../../etc/passwd", "..", ".", "", "a/b\\c"] {
            let path = store.path(username);
            assert_eq!(path.parent(), Some(Path::new("memory/user")));
            assert!(path.starts_with("memory/user"));
        }
    }

    #[tokio::test]
    async fn missing_memory_is_empty_and_saved_memory_can_be_replaced() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);

        assert_eq!(store.load(42, "young").await.unwrap(), "");
        store
            .save(42, "young", "# 使用者筆記\n\n- 常玩 CS2\n")
            .await
            .unwrap();
        assert_eq!(
            store.load(42, "young").await.unwrap(),
            "# 使用者筆記\n\n- 常玩 CS2\n"
        );

        store
            .save(42, "young", "# 使用者筆記\n\n- 喜歡簡短回覆\n")
            .await
            .unwrap();
        assert_eq!(
            store.load(42, "young").await.unwrap(),
            "# 使用者筆記\n\n- 喜歡簡短回覆\n"
        );

        let stored = tokio::fs::read_to_string(directory.join("young.md"))
            .await
            .unwrap();
        assert_eq!(
            stored,
            "<!-- discord-user-id: 42 -->\n# 使用者筆記\n\n- 喜歡簡短回覆\n"
        );

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn memory_follows_user_id_when_username_changes() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store.save(42, "old_name", "- 常玩 CS2").await.unwrap();

        assert_eq!(store.load(42, "new_name").await.unwrap(), "- 常玩 CS2\n");
        assert!(!directory.join("old_name.md").exists());
        assert!(directory.join("new_name.md").exists());

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn another_account_cannot_inherit_or_overwrite_a_username_memory() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store.save(1, "shared", "- 使用者一的偏好").await.unwrap();
        store.save(2, "shared", "- 使用者二的偏好").await.unwrap();

        assert_eq!(store.load(1, "shared").await.unwrap(), "- 使用者一的偏好\n");
        assert_eq!(store.load(2, "shared").await.unwrap(), "- 使用者二的偏好\n");
        assert!(directory.join("shared.md").exists());
        assert!(directory.join("shared-2.md").exists());

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn memory_directory_and_file_are_private() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store.save(42, "young", "- 常玩 CS2").await.unwrap();

        let directory_mode = std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(directory.join("young.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(directory_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }
}
