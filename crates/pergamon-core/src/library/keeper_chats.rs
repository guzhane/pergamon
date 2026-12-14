//! Persistent Library Keeper chat threads and messages stored in `library.db`.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::library::{LibraryDb, utc_now_iso8601, uuidv7, write_tx};

/// Maximum title length stored for a Keeper chat thread.
pub const MAX_CHAT_TITLE_CHARS: usize = 96;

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

    /// Lists all messages in chronological order for a chat owned by `profile_id`.
    pub fn list_keeper_messages(
        &self,
        chat_id: &str,
        profile_id: Option<&str>,
    ) -> Result<Vec<KeeperChatMessage>> {
        if self.get_keeper_chat(chat_id, profile_id)?.is_none() {
            return Ok(Vec::new());
        }

        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT message_id, chat_id, role, content, tier, model, \
                    citations_json, safety_banner_json, created_at \
             FROM keeper_messages \
             WHERE chat_id = ?1 \
             ORDER BY created_at ASC, message_id ASC",
        )?;

        let rows = stmt
            .query_map(params![chat_id], |row| {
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

    /// Appends a message to an existing Keeper chat and bumps its `updated_at` timestamp.
    pub fn append_keeper_message(&self, msg: NewKeeperMessage<'_>) -> Result<KeeperChatMessage> {
        let message_id = uuidv7();
        let now = utc_now_iso8601();

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;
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

        db.append_keeper_message(NewKeeperMessage {
            chat_id: &anon_chat.chat_id,
            role: "user",
            content: "How do I purify water?",
            tier: "",
            model: "",
            citations_json: "[]",
            safety_banner_json: "",
        })
        .expect("append user msg");

        db.append_keeper_message(NewKeeperMessage {
            chat_id: &anon_chat.chat_id,
            role: "assistant",
            content: "Boil for 1 minute [1].",
            tier: "tier2",
            model: "qwen2.5:1.5b",
            citations_json: "[]",
            safety_banner_json: "",
        })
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
            .list_keeper_messages(&anon_chat.chat_id, None)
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
}
