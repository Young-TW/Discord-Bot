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

use crate::platform::UserId;

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);
// Leave room for collision suffixes and temporary-file metadata on common filesystems.
const MAX_FILE_STEM_BYTES: usize = 160;
const DISCORD_MEMORY_HEADER_PREFIX: &str = "<!-- discord-user-id: ";
const MEMORY_HEADER_PREFIX: &str = "<!-- platform-user-id: ";
pub const MAX_USER_MEMORY_CHARS: usize = 8_000;

#[derive(Debug, PartialEq, Eq)]
pub struct UserMemoryEntry {
    pub user_id: UserId,
    pub file_name: String,
    pub memory: String,
}

pub struct UserMemoryStore {
    directory: PathBuf,
    locks: Mutex<HashMap<UserId, Arc<AsyncMutex<()>>>>,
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

    pub async fn load(&self, user_id: &UserId, username: &str) -> Result<String> {
        // Coordinate filename collision checks and renames across different user IDs.
        let _path_guard = self.path_lock.lock().await;
        let expected_path = self.path(username);
        match read_memory_file(&expected_path).await? {
            MemoryFile::Present { owner, memory } if owner == *user_id => return Ok(memory),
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
                user_id = %user_id,
                "failed to rename user memory after username change"
            );
        }
        Ok(memory)
    }

    pub async fn lock(&self, user_id: &UserId) -> OwnedAsyncMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(
                locks
                    .entry(user_id.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        lock.lock_owned().await
    }

    pub async fn save(&self, user_id: &UserId, username: &str, memory: &str) -> Result<()> {
        let _path_guard = self.path_lock.lock().await;
        self.create_private_directory().await?;
        let expected_path = self.path(username);
        let existing = self.find_by_user_id(user_id).await?;
        let path = match read_memory_file(&expected_path).await? {
            MemoryFile::Present { owner, .. } if owner == *user_id => expected_path,
            MemoryFile::Present { .. } => match existing {
                Some((path, _)) => path,
                None => self.available_collision_path(user_id, username).await?,
            },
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
        let stored_memory = stored_memory(user_id, memory)?;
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

    pub async fn list(&self) -> Result<Vec<UserMemoryEntry>> {
        let _path_guard = self.path_lock.lock().await;
        let mut directory_entries = match tokio::fs::read_dir(&self.directory).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to read user memory directory {}",
                        self.directory.display()
                    )
                });
            }
        };

        let mut memories = Vec::new();
        while let Some(entry) = directory_entries.next_entry().await.with_context(|| {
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
            let Ok((user_id, memory)) = parse_stored_memory(&stored) else {
                continue;
            };
            memories.push(UserMemoryEntry {
                user_id,
                file_name: entry.file_name().to_string_lossy().into_owned(),
                memory: memory.to_owned(),
            });
        }

        memories.sort_by(|left, right| {
            left.user_id
                .platform()
                .cmp(right.user_id.platform())
                .then_with(|| left.user_id.as_str().cmp(right.user_id.as_str()))
                .then_with(|| left.file_name.cmp(&right.file_name))
        });
        Ok(memories)
    }

    pub async fn delete(&self, user_id: &UserId, username: &str) -> Result<bool> {
        let _path_guard = self.path_lock.lock().await;
        let expected_path = self.path(username);
        let existing_path = match read_memory_file(&expected_path).await? {
            MemoryFile::Present { owner, .. } if owner == *user_id => Some(expected_path),
            MemoryFile::Present { .. } | MemoryFile::Missing => {
                self.find_by_user_id(user_id).await?.map(|(path, _)| path)
            }
        };

        let Some(path) = existing_path else {
            return Ok(false);
        };
        tokio::fs::remove_file(&path)
            .await
            .with_context(|| format!("failed to delete user memory {}", path.display()))?;
        Ok(true)
    }

    async fn find_by_user_id(&self, user_id: &UserId) -> Result<Option<(PathBuf, String)>> {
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
            if owner == *user_id {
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

    async fn available_collision_path(&self, user_id: &UserId, username: &str) -> Result<PathBuf> {
        let filename = if user_id.platform() == "discord" {
            format!(
                "{}-{}",
                safe_file_stem(username),
                safe_file_stem(user_id.as_str())
            )
        } else {
            format!(
                "{}-{}-{}",
                safe_file_stem(username),
                safe_file_stem(user_id.platform()),
                safe_file_stem(user_id.as_str())
            )
        };
        let filename = safe_file_stem(&filename);

        for suffix in 1_u64.. {
            let suffix = if suffix > 1 {
                format!("-{suffix}")
            } else {
                String::new()
            };
            let path = self.directory.join(format!("{filename}{suffix}.md"));
            match read_memory_file(&path).await {
                Ok(MemoryFile::Missing) => return Ok(path),
                Ok(MemoryFile::Present { owner, .. }) if owner == *user_id => return Ok(path),
                Ok(MemoryFile::Present { .. }) => {}
                Err(error) if is_invalid_memory_file(&error) => {
                    tracing::warn!(
                        error = ?error,
                        path = %path.display(),
                        "skipping malformed user memory collision candidate"
                    );
                }
                Err(error) => return Err(error),
            }
        }

        unreachable!("an unused collision path must exist in a finite directory")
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
    Present { owner: UserId, memory: String },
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

fn is_invalid_memory_file(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_none_or(|error| error.kind() == std::io::ErrorKind::InvalidData)
}

fn stored_memory(user_id: &UserId, memory: &str) -> Result<String> {
    let header = if user_id.platform() == "discord" {
        user_id
            .as_str()
            .parse::<u64>()
            .context("Discord memory requires a numeric user ID")?;
        format!("{DISCORD_MEMORY_HEADER_PREFIX}{} -->", user_id.as_str())
    } else {
        let identity = serde_json::to_string(user_id).context("failed to encode user identity")?;
        format!("{MEMORY_HEADER_PREFIX}{identity} -->")
    };
    Ok(format!("{header}\n{}\n", memory.trim()))
}

fn parse_stored_memory(stored: &str) -> Result<(UserId, &str)> {
    let (header, memory) = stored
        .split_once('\n')
        .ok_or_else(|| anyhow!("user memory is missing its owner header"))?;
    let identity = header
        .strip_prefix(DISCORD_MEMORY_HEADER_PREFIX)
        .or_else(|| header.strip_prefix(MEMORY_HEADER_PREFIX))
        .and_then(|suffix| suffix.strip_suffix(" -->"))
        .ok_or_else(|| anyhow!("user memory has an invalid owner header"))?;

    if header.starts_with(DISCORD_MEMORY_HEADER_PREFIX) {
        let user_id = identity
            .parse::<u64>()
            .context("user memory has an invalid Discord user ID")?;
        return Ok((UserId::new("discord", user_id.to_string()), memory));
    }

    let user_id = serde_json::from_str(identity).context("user memory has an invalid user ID")?;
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
    let stem = bounded_file_stem(&stem);

    if stem.is_empty() || stem.chars().all(|character| character == '.') {
        "unknown".to_owned()
    } else {
        stem
    }
}

fn bounded_file_stem(stem: &str) -> String {
    if stem.len() <= MAX_FILE_STEM_BYTES {
        return stem.to_owned();
    }

    let mut boundary = MAX_FILE_STEM_BYTES;
    while !stem.is_char_boundary(boundary) {
        boundary -= 1;
    }
    stem[..boundary].to_owned()
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEST_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

    fn test_user(id: u64) -> UserId {
        UserId::new("discord", id.to_string())
    }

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

        assert_eq!(store.load(&test_user(42), "young").await.unwrap(), "");
        store
            .save(&test_user(42), "young", "# 使用者筆記\n\n- 常玩 CS2\n")
            .await
            .unwrap();
        assert_eq!(
            store.load(&test_user(42), "young").await.unwrap(),
            "# 使用者筆記\n\n- 常玩 CS2\n"
        );

        store
            .save(&test_user(42), "young", "# 使用者筆記\n\n- 喜歡簡短回覆\n")
            .await
            .unwrap();
        assert_eq!(
            store.load(&test_user(42), "young").await.unwrap(),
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
        store
            .save(&test_user(42), "old_name", "- 常玩 CS2")
            .await
            .unwrap();

        assert_eq!(
            store.load(&test_user(42), "new_name").await.unwrap(),
            "- 常玩 CS2\n"
        );
        assert!(!directory.join("old_name.md").exists());
        assert!(directory.join("new_name.md").exists());

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn another_account_cannot_inherit_or_overwrite_a_username_memory() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store
            .save(&test_user(1), "shared", "- 使用者一的偏好")
            .await
            .unwrap();
        store
            .save(&test_user(2), "shared", "- 使用者二的偏好")
            .await
            .unwrap();

        assert_eq!(
            store.load(&test_user(1), "shared").await.unwrap(),
            "- 使用者一的偏好\n"
        );
        assert_eq!(
            store.load(&test_user(2), "shared").await.unwrap(),
            "- 使用者二的偏好\n"
        );
        assert!(directory.join("shared.md").exists());
        assert!(directory.join("shared-2.md").exists());

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn identical_account_ids_on_different_platforms_do_not_share_memory() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        let matrix = UserId::new("matrix", "42");
        let telegram = UserId::new("telegram", "42");

        store
            .save(&matrix, "shared", "- Matrix 使用者")
            .await
            .unwrap();
        store
            .save(&telegram, "shared", "- Telegram 使用者")
            .await
            .unwrap();

        assert_eq!(
            store.load(&matrix, "shared").await.unwrap(),
            "- Matrix 使用者\n"
        );
        assert_eq!(
            store.load(&telegram, "shared").await.unwrap(),
            "- Telegram 使用者\n"
        );
        let stored = tokio::fs::read_to_string(directory.join("shared-telegram-42.md"))
            .await
            .unwrap();
        assert_eq!(
            stored,
            "<!-- platform-user-id: {\"platform\":\"telegram\",\"id\":\"42\"} -->\n- Telegram 使用者\n"
        );

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn opaque_ids_with_the_same_safe_filename_cannot_overwrite_each_other() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        let users = [
            ("@alice:one", "- 第一位使用者"),
            ("@alice/one", "- 第二位使用者"),
            ("@alice\\one", "- 第三位使用者"),
        ];

        for (native_id, memory) in &users {
            store
                .save(&UserId::new("matrix", *native_id), "shared", memory)
                .await
                .unwrap();
        }

        for (native_id, memory) in users {
            assert_eq!(
                store
                    .load(&UserId::new("matrix", native_id), "shared")
                    .await
                    .unwrap(),
                format!("{memory}\n")
            );
        }
        assert!(directory.join("shared-matrix-_alice_one.md").exists());
        assert!(directory.join("shared-matrix-_alice_one-2.md").exists());

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn long_opaque_ids_use_bounded_unique_filenames() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        let username = "長".repeat(100);
        let prefix = "x".repeat(400);
        let native_ids = [
            format!("{prefix}:one"),
            format!("{prefix}/two"),
            format!("{prefix}\\three"),
        ];

        for (index, native_id) in native_ids.iter().enumerate() {
            store
                .save(
                    &UserId::new("matrix", native_id),
                    &username,
                    &format!("- 使用者 {index}"),
                )
                .await
                .unwrap();
        }

        for (index, native_id) in native_ids.iter().enumerate() {
            assert_eq!(
                store
                    .load(&UserId::new("matrix", native_id), &username)
                    .await
                    .unwrap(),
                format!("- 使用者 {index}\n")
            );
        }
        let mut files = tokio::fs::read_dir(&directory).await.unwrap();
        while let Some(file) = files.next_entry().await.unwrap() {
            assert!(file.file_name().len() <= 223);
        }

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn malformed_collision_file_is_occupied_but_does_not_block_the_next_path() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        let first = UserId::new("matrix", "@alice:one");
        let second = UserId::new("matrix", "@alice/one");
        store
            .save(&first, "shared", "- 第一位使用者")
            .await
            .unwrap();

        let malformed_path = directory.join("shared-matrix-_alice_one.md");
        tokio::fs::write(&malformed_path, "malformed memory\n")
            .await
            .unwrap();
        store
            .save(&second, "shared", "- 第二位使用者")
            .await
            .unwrap();

        assert_eq!(
            store.load(&second, "shared").await.unwrap(),
            "- 第二位使用者\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(&malformed_path).await.unwrap(),
            "malformed memory\n"
        );
        assert!(directory.join("shared-matrix-_alice_one-2.md").exists());

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn owner_commands_can_list_and_delete_memory_without_affecting_other_users() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store
            .save(&test_user(42), "old_name", "- 使用者四十二")
            .await
            .unwrap();
        store
            .save(&test_user(7), "other", "- 使用者七")
            .await
            .unwrap();

        let memories = store.list().await.unwrap();
        assert_eq!(memories.len(), 2);
        assert_eq!(memories[0].user_id, test_user(42));
        assert_eq!(memories[0].file_name, "old_name.md");
        assert_eq!(memories[0].memory, "- 使用者四十二\n");
        assert_eq!(memories[1].user_id, test_user(7));
        assert_eq!(memories[1].file_name, "other.md");
        assert_eq!(memories[1].memory, "- 使用者七\n");

        // The immutable ID finds and deletes the file even after a username change.
        assert!(store.delete(&test_user(42), "new_name").await.unwrap());
        assert!(!store.delete(&test_user(42), "new_name").await.unwrap());
        assert!(!directory.join("old_name.md").exists());
        assert_eq!(
            store.load(&test_user(7), "other").await.unwrap(),
            "- 使用者七\n"
        );

        let memories = store.list().await.unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].user_id, test_user(7));

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn delete_cannot_remove_another_accounts_username_file() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store
            .save(&test_user(42), "shared", "- 使用者四十二")
            .await
            .unwrap();

        assert!(!store.delete(&test_user(7), "shared").await.unwrap());
        assert_eq!(
            store.load(&test_user(42), "shared").await.unwrap(),
            "- 使用者四十二\n"
        );

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn memory_directory_and_file_are_private() {
        let directory = test_directory();
        let store = UserMemoryStore::new(&directory);
        store
            .save(&test_user(42), "young", "- 常玩 CS2")
            .await
            .unwrap();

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
