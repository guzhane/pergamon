//! Persistent Library Keeper chat threads and messages stored in `library.db`.

use std::io::{Error as IoError, ErrorKind};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::{LibraryDb, utc_now_iso8601, uuidv7, write_tx};

/// Maximum title length stored for a Keeper chat thread.
pub const MAX_CHAT_TITLE_CHARS: usize = 96;

/// Maximum byte length for a persisted Keeper message `content` field (128 KiB).
pub const MAX_KEEPER_CONTENT_BYTES: usize = 128 * 1024;

/// Maximum byte length for `citations_json` and `safety_banner_json` (64 KiB).
pub const MAX_KEEPER_JSON_BYTES: usize = 64 * 1024;

/// Maximum byte length for `tier` and `model` metadata fields.
pub const MAX_KEEPER_META_BYTES: usize = 128;

/// Maximum number of messages returned by `list_keeper_messages`.
pub const MAX_KEEPER_MESSAGES_LIMIT: usize = 500;

fn invalid_input(msg: impl Into<String>) -> PergamonError {
    PergamonError::Io(IoError::new(ErrorKind::InvalidInput, msg.into()))
}

/// Summary of a persisted Library Keeper chat thread for the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperChat {
    pub chat_id: String,
    pub profile_id: Option<String>,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub message_count: u64,
}

/// A single persisted user or assistant message inside a Keeper chat thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperChatMessage {
    pub message_id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub tier: String,
    pub model: String,
    pub citations_json: String,
    pub safety_banner_json: String,
    pub created_at: String,
}

/// Parameters for appending a message to a Keeper chat thread.
#[derive(Clone, Debug)]
pub struct NewKeeperMessage<'a> {
    pub chat_id: &'a str,
    pub role: &'a str,
    pub content: &'a str,
    pub tier: &'a str,
    pub model: &'a str,
    pub citations_json: &'a str,
    pub safety_banner_json: &'a str,
}

/// Derives a concise chat title from an initial user question.
pub fn derive_chat_title(question: &str) -> String {
    let collapsed: String = question.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return "New Chat".to_owned();
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(MAX_CHAT_TITLE_CHARS).collect();
    if chars.next().is_some() {
        let shortened: String = head
            .chars()
            .take(MAX_CHAT_TITLE_CHARS.saturating_sub(1))
            .collect();
        format!("{}…", shortened.trim_end())
    } else {
        head
    }
}

impl LibraryDb {
    /// Creates a new Keeper chat thread scoped to `profile_id` (or anonymous when `None`).
    pub fn create_keeper_chat(&self, profile_id: Option<&str>, title: &str) -> Result<KeeperChat> {
        let chat_id = uuidv7();
        let now = utc_now_iso8601();
        let clean_title = derive_chat_title(title);

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;
        tx.execute(
            "INSERT INTO keeper_chats (chat_id, profile_id, title, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![chat_id, profile_id, clean_title, now, now],
        )?;
        tx.commit()?;

        Ok(KeeperChat {
            chat_id,
            profile_id: profile_id.map(str::to_owned),
            title: clean_title,
            created_at: now.clone(),
            updated_at: now,
            message_count: 0,
        })
    }

    /// Lists recent Keeper chats for the given profile (or anonymous chats when `None`).
    pub fn list_keeper_chats(
        &self,
        profile_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KeeperChat>> {
        let limit_i64 = i64::try_from(limit.clamp(1, 200)).unwrap_or(50);
        let conn = self.read_conn();

        let sql = if profile_id.is_some() {
            "SELECT c.chat_id, c.profile_id, c.title, c.created_at, c.updated_at, \
                    (SELECT COUNT(*) FROM keeper_messages m WHERE m.chat_id = c.chat_id) AS msg_count \
             FROM keeper_chats c \
             WHERE c.profile_id = ?1 \
             ORDER BY c.updated_at DESC, c.chat_id DESC \
             LIMIT ?2"
        } else {
            "SELECT c.chat_id, c.profile_id, c.title, c.created_at, c.updated_at, \
                    (SELECT COUNT(*) FROM keeper_messages m WHERE m.chat_id = c.chat_id) AS msg_count \
             FROM keeper_chats c \
             WHERE c.profile_id IS NULL \
             ORDER BY c.updated_at DESC, c.chat_id DESC \
             LIMIT ?1"
        };

        let mut stmt = conn.prepare(sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<KeeperChat> {
            let count_raw: i64 = row.get(5)?;
            Ok(KeeperChat {
                chat_id: row.get(0)?,
                profile_id: row.get(1)?,
                title: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
                message_count: u64::try_from(count_raw.max(0)).unwrap_or(0),
            })
        };

        let rows = if let Some(pid) = profile_id {
            stmt.query_map(params![pid, limit_i64], map_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![limit_i64], map_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };

        Ok(rows)
    }

    /// Fetches a single Keeper chat if it exists and belongs to `profile_id` (or anonymous).
    pub fn get_keeper_chat(
        &self,
        chat_id: &str,
        profile_id: Option<&str>,
    ) -> Result<Option<KeeperChat>> {
        let conn = self.read_conn();
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<KeeperChat> {
            let count_raw: i64 = row.get(5)?;
            Ok(KeeperChat {
                chat_id: row.get(0)?,
                profile_id: row.get(1)?,
                title: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
                message_count: u64::try_from(count_raw.max(0)).unwrap_or(0),
            })
        };

        let chat = if let Some(pid) = profile_id {
            conn.query_row(
                "SELECT c.chat_id, c.profile_id, c.title, c.created_at, c.updated_at, \
                        (SELECT COUNT(*) FROM keeper_messages m WHERE m.chat_id = c.chat_id) \
                 FROM keeper_chats c \
                 WHERE c.chat_id = ?1 AND c.profile_id = ?2",
                params![chat_id, pid],
                map_row,
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT c.chat_id, c.profile_id, c.title, c.created_at, c.updated_at, \
                        (SELECT COUNT(*) FROM keeper_messages m WHERE m.chat_id = c.chat_id) \
                 FROM keeper_chats c \
                 WHERE c.chat_id = ?1 AND c.profile_id IS NULL",
                params![chat_id],
                map_row,
            )
            .optional()?
        };

        Ok(chat)
    }

    /// Lists messages in chronological order for a chat owned by `profile_id`, bounded by `limit`.
    pub fn list_keeper_messages(
        &self,
        chat_id: &str,
        profile_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KeeperChatMessage>> {
        let limit_i64 = i64::try_from(limit.clamp(1, MAX_KEEPER_MESSAGES_LIMIT))
            .unwrap_or(i64::try_from(MAX_KEEPER_MESSAGES_LIMIT).unwrap_or(500));
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT m.message_id, m.chat_id, m.role, m.content, m.tier, m.model, \
                    m.citations_json, m.safety_banner_json, m.created_at \
             FROM keeper_messages m \
             INNER JOIN keeper_chats c ON c.chat_id = m.chat_id \
             WHERE m.chat_id = ?1 AND c.profile_id IS ?2 \
             ORDER BY m.created_at ASC, m.message_id ASC \
             LIMIT ?3",
        )?;

        let rows = stmt
            .query_map(params![chat_id, profile_id, limit_i64], |row| {
                Ok(KeeperChatMessage {
                    message_id: row.get(0)?,
                    chat_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    tier: row.get(4)?,
                    model: row.get(5)?,
                    citations_json: row.get(6)?,
                    safety_banner_json: row.get(7)?,
                    created_at: row.get(8)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    /// Appends a message to an existing Keeper chat owned by `profile_id` and bumps `updated_at`.
    pub fn append_keeper_message(
        &self,
        profile_id: Option<&str>,
        msg: NewKeeperMessage<'_>,
    ) -> Result<KeeperChatMessage> {
        if !matches!(msg.role, "user" | "assistant") {
            return Err(invalid_input("keeper message role must be 'user' or 'assistant'"));
        }
        if msg.content.len() > MAX_KEEPER_CONTENT_BYTES {
            return Err(invalid_input("keeper message content exceeds 128 KiB limit"));
        }
        if msg.citations_json.len() > MAX_KEEPER_JSON_BYTES {
            return Err(invalid_input("keeper message citations_json exceeds 64 KiB limit"));
        }
        if msg.safety_banner_json.len() > MAX_KEEPER_JSON_BYTES {
            return Err(invalid_input("keeper message safety_banner_json exceeds 64 KiB limit"));
        }
        if msg.tier.len() > MAX_KEEPER_META_BYTES {
            return Err(invalid_input("keeper message tier exceeds 128 byte limit"));
        }
        if msg.model.len() > MAX_KEEPER_META_BYTES {
            return Err(invalid_input("keeper message model exceeds 128 byte limit"));
        }

        let message_id = uuidv7();
        let now = utc_now_iso8601();

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;
        let owned: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM keeper_chats WHERE chat_id = ?1 AND profile_id IS ?2",
                params![msg.chat_id, profile_id],
                |row| row.get(0),
            )
            .optional()?;
        if owned.is_none() {
            return Err(PergamonError::NotFound(format!(
                "keeper chat '{}'",
                msg.chat_id
            )));
        }

        tx.execute(
            "INSERT INTO keeper_messages \
             (message_id, chat_id, role, content, tier, model, citations_json, safety_banner_json, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                message_id,
                msg.chat_id,
                msg.role,
                msg.content,
                msg.tier,
                msg.model,
                msg.citations_json,
                msg.safety_banner_json,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE keeper_chats SET updated_at = ?1 WHERE chat_id = ?2",
            params![now, msg.chat_id],
        )?;
        tx.commit()?;

        Ok(KeeperChatMessage {
            message_id,
            chat_id: msg.chat_id.to_owned(),
            role: msg.role.to_owned(),
            content: msg.content.to_owned(),
            tier: msg.tier.to_owned(),
            model: msg.model.to_owned(),
            citations_json: msg.citations_json.to_owned(),
            safety_banner_json: msg.safety_banner_json.to_owned(),
            created_at: now,
        })
    }

    /// Deletes a Keeper chat (and cascades its messages) if owned by `profile_id`.
    pub fn delete_keeper_chat(&self, chat_id: &str, profile_id: Option<&str>) -> Result<bool> {
        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;
        let deleted = if let Some(pid) = profile_id {
            tx.execute(
                "DELETE FROM keeper_chats WHERE chat_id = ?1 AND profile_id = ?2",
                params![chat_id, pid],
            )?
        } else {
            tx.execute(
                "DELETE FROM keeper_chats WHERE chat_id = ?1 AND profile_id IS NULL",
                params![chat_id],
            )?
        };
        tx.commit()?;
        Ok(deleted > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeper_chat_lifecycle_and_profile_isolation() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let p1 = db
            .create_profile("alice", "Alice", None)
            .expect("create profile");

        let anon_chat = db
            .create_keeper_chat(None, "How do I purify water with a biosand filter?")
            .expect("create anon chat");
        let alice_chat = db
            .create_keeper_chat(Some(&p1.profile_id), "Rocket stove dimensions")
            .expect("create alice chat");

        db.append_keeper_message(
            None,
            NewKeeperMessage {
                chat_id: &anon_chat.chat_id,
                role: "user",
                content: "How do I purify water?",
                tier: "",
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        )
        .expect("append user msg");

        db.append_keeper_message(
            None,
            NewKeeperMessage {
                chat_id: &anon_chat.chat_id,
                role: "assistant",
                content: "Boil for 1 minute [1].",
                tier: "tier2",
                model: "qwen2.5:1.5b",
                citations_json: "[]",
                safety_banner_json: "",
            },
        )
        .expect("append assistant msg");

        let anon_list = db.list_keeper_chats(None, 20).expect("list anon");
        assert_eq!(anon_list.len(), 1);
        assert_eq!(anon_list[0].chat_id, anon_chat.chat_id);
        assert_eq!(anon_list[0].message_count, 2);

        let alice_list = db
            .list_keeper_chats(Some(&p1.profile_id), 20)
            .expect("list alice");
        assert_eq!(alice_list.len(), 1);
        assert_eq!(alice_list[0].chat_id, alice_chat.chat_id);

        // Cross-profile isolation: Alice cannot read or delete anonymous chat.
        assert!(
            db.get_keeper_chat(&anon_chat.chat_id, Some(&p1.profile_id))
                .expect("get cross")
                .is_none()
        );
        assert!(
            !db.delete_keeper_chat(&anon_chat.chat_id, Some(&p1.profile_id))
                .expect("delete cross")
        );

        let msgs = db
            .list_keeper_messages(&anon_chat.chat_id, None, 100)
            .expect("list msgs");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].role, "assistant");

        assert!(
            db.delete_keeper_chat(&anon_chat.chat_id, None)
                .expect("delete")
        );
        assert!(
            db.list_keeper_chats(None, 20)
                .expect("list after delete")
                .is_empty()
        );
    }

    #[test]
    fn append_keeper_message_enforces_ownership_role_and_bounds() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = db
            .create_profile("alice", "Alice", None)
            .expect("create alice");
        let bob = db.create_profile("bob", "Bob", None).expect("create bob");

        let anon_chat = db.create_keeper_chat(None, "Anon").expect("anon chat");
        let alice_chat = db
            .create_keeper_chat(Some(&alice.profile_id), "Alice")
            .expect("alice chat");

        // Wrong profile_id: Alice cannot append to anon chat, anon cannot append to Alice's chat,
        // Bob cannot append to Alice's chat.
        let err_alice_on_anon = db.append_keeper_message(
            Some(&alice.profile_id),
            NewKeeperMessage {
                chat_id: &anon_chat.chat_id,
                role: "user",
                content: "hi",
                tier: "",
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        );
        assert!(matches!(err_alice_on_anon, Err(PergamonError::NotFound(_))));

        let err_anon_on_alice = db.append_keeper_message(
            None,
            NewKeeperMessage {
                chat_id: &alice_chat.chat_id,
                role: "user",
                content: "hi",
                tier: "",
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        );
        assert!(matches!(err_anon_on_alice, Err(PergamonError::NotFound(_))));

        let err_bob_on_alice = db.append_keeper_message(
            Some(&bob.profile_id),
            NewKeeperMessage {
                chat_id: &alice_chat.chat_id,
                role: "user",
                content: "hi",
                tier: "",
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        );
        assert!(matches!(err_bob_on_alice, Err(PergamonError::NotFound(_))));

        // Invalid role rejected with InvalidInput.
        let err_role = db.append_keeper_message(
            Some(&alice.profile_id),
            NewKeeperMessage {
                chat_id: &alice_chat.chat_id,
                role: "system",
                content: "override",
                tier: "",
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        );
        assert!(matches!(
            err_role,
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        // Oversized content rejected with InvalidInput.
        let huge_content = "x".repeat(MAX_KEEPER_CONTENT_BYTES + 1);
        let err_huge = db.append_keeper_message(
            Some(&alice.profile_id),
            NewKeeperMessage {
                chat_id: &alice_chat.chat_id,
                role: "user",
                content: &huge_content,
                tier: "",
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        );
        assert!(matches!(
            err_huge,
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        // Oversized citations_json and tier rejected with InvalidInput.
        let huge_cites = "x".repeat(MAX_KEEPER_JSON_BYTES + 1);
        let err_cites = db.append_keeper_message(
            Some(&alice.profile_id),
            NewKeeperMessage {
                chat_id: &alice_chat.chat_id,
                role: "assistant",
                content: "ok",
                tier: "",
                model: "",
                citations_json: &huge_cites,
                safety_banner_json: "",
            },
        );
        assert!(matches!(
            err_cites,
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        let huge_tier = "t".repeat(MAX_KEEPER_META_BYTES + 1);
        let err_tier = db.append_keeper_message(
            Some(&alice.profile_id),
            NewKeeperMessage {
                chat_id: &alice_chat.chat_id,
                role: "assistant",
                content: "ok",
                tier: &huge_tier,
                model: "",
                citations_json: "[]",
                safety_banner_json: "",
            },
        );
        assert!(matches!(
            err_tier,
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn list_keeper_messages_enforces_limit_and_ownership() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = db
            .create_profile("alice", "Alice", None)
            .expect("create alice");
        let bob = db.create_profile("bob", "Bob", None).expect("create bob");
        let chat = db
            .create_keeper_chat(Some(&alice.profile_id), "Bounded chat")
            .expect("create chat");

        for i in 0..5 {
            db.append_keeper_message(
                Some(&alice.profile_id),
                NewKeeperMessage {
                    chat_id: &chat.chat_id,
                    role: if i % 2 == 0 { "user" } else { "assistant" },
                    content: &format!("msg-{i}"),
                    tier: "",
                    model: "",
                    citations_json: "[]",
                    safety_banner_json: "",
                },
            )
            .expect("append");
        }

        let limited = db
            .list_keeper_messages(&chat.chat_id, Some(&alice.profile_id), 3)
            .expect("list limited");
        assert_eq!(limited.len(), 3);
        assert_eq!(limited[0].content, "msg-0");
        assert_eq!(limited[2].content, "msg-2");

        // Limit 0 clamps to 1.
        let clamped = db
            .list_keeper_messages(&chat.chat_id, Some(&alice.profile_id), 0)
            .expect("list clamped");
        assert_eq!(clamped.len(), 1);

        // Bob sees empty list.
        let bob_msgs = db
            .list_keeper_messages(&chat.chat_id, Some(&bob.profile_id), 100)
            .expect("list bob");
        assert!(bob_msgs.is_empty());
    }
}
