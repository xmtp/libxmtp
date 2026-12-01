//! Raw legacy SQL extraction. Current SDK models must not define these rows.
use crate::{MigrationError, MigrationReport, RecordError};
use diesel::{connection::DefaultLoadingMode, prelude::*, sql_types::*};
use prost::Message;
use std::collections::BTreeMap;
use xmtp_proto::xmtp::{
    device_sync::{
        BackupMetadataSave,
        backup_element::Element,
        consent_backup::{ConsentSave, ConsentStateSave},
        group_backup::GroupSave,
        message_backup::GroupMessageSave,
    },
    message_contents::EncodedContent,
};

const GROUP_PAGE: i64 = 64;
const MAX_ROW_BYTES: i64 = 64 * 1024 * 1024;
const ELIGIBLE_GROUPS: &str =
    "FROM groups WHERE conversation_type IN (1, 2) AND membership_state IN (1, 2, 3, 5)";
// implements: MIG-011
const NORMALIZE_LEGACY_DMS: &str = "
WITH members AS (
    SELECT id,
           unhex(substr(dm_id, 4, 64)) AS first_inbox,
           unhex(substr(dm_id, 69, 64)) AS second_inbox
    FROM groups
    WHERE conversation_type = 2
      AND membership_state IN (1, 2, 3, 5)
      AND typeof(dm_id) = 'text'
      AND length(CAST(dm_id AS BLOB)) = 132
      AND substr(dm_id, 1, 3) = 'dm:'
      AND substr(dm_id, 68, 1) = ':'
), pairs AS (
    SELECT id, first_inbox = second_inbox AS is_self,
           'dm:' || lower(hex(min(first_inbox, second_inbox))) || ':' ||
                    lower(hex(max(first_inbox, second_inbox))) AS canonical_id
    FROM members
    WHERE length(first_inbox) = 32 AND length(second_inbox) = 32
)
UPDATE groups
SET dm_id = pairs.canonical_id,
    membership_state = CASE WHEN pairs.is_self THEN 4 ELSE groups.membership_state END
FROM pairs
WHERE groups.id = pairs.id AND (pairs.is_self OR groups.dm_id != pairs.canonical_id);";
// Deletion authority is stored; content type is decoded after row admission.
/// The deleter of the earliest legacy tombstone that may delete `m`: same
/// group, and its deleter is the author or a recorded super admin.
// implements: MIG-010
const DELETED_BY: &str = "(SELECT d.deleted_by_inbox_id FROM message_deletions d WHERE d.deleted_message_id=m.id AND d.group_id=m.group_id AND (d.deleted_by_inbox_id=m.sender_inbox_id OR d.is_super_admin_deletion=1) ORDER BY d.deleted_at_ns, d.id LIMIT 1)";
const ELIGIBLE_MESSAGES: &str = "FROM group_messages m JOIN groups g ON m.group_id = g.id WHERE g.conversation_type IN (1, 2) AND g.membership_state IN (1, 2, 3, 5) AND m.kind = 1 AND m.expire_at_ns IS NULL";

#[derive(QueryableByName)]
struct GroupId {
    #[diesel(sql_type = Binary)]
    id: Vec<u8>,
}

#[derive(QueryableByName)]
struct Group {
    #[diesel(sql_type = Binary)]
    id: Vec<u8>,
    #[diesel(sql_type = BigInt)]
    created_at_ns: i64,
    #[diesel(sql_type = Integer)]
    membership_state: i32,
    #[diesel(sql_type = BigInt)]
    installations_last_checked: i64,
    #[diesel(sql_type = Text)]
    added_by_inbox_id: String,
    #[diesel(sql_type = Nullable<BigInt>)]
    sequence_id: Option<i64>,
    #[diesel(sql_type = BigInt)]
    rotated_at_ns: i64,
    #[diesel(sql_type = Integer)]
    conversation_type: i32,
    #[diesel(sql_type = Nullable<Text>)]
    dm_id: Option<String>,
    #[diesel(sql_type = Nullable<BigInt>)]
    last_message_ns: Option<i64>,
    #[diesel(sql_type = Nullable<BigInt>)]
    message_disappear_from_ns: Option<i64>,
    #[diesel(sql_type = Nullable<BigInt>)]
    message_disappear_in_ns: Option<i64>,
    #[diesel(sql_type = Nullable<Text>)]
    paused_for_version: Option<String>,
}

#[derive(QueryableByName)]
struct MessageRow {
    /// The earliest authorized legacy deleter of this message, if any.
    #[diesel(sql_type = Nullable<Text>)]
    deleted_by: Option<String>,
    #[diesel(sql_type = Binary)]
    id: Vec<u8>,
    #[diesel(sql_type = Binary)]
    group_id: Vec<u8>,
    #[diesel(sql_type = Binary)]
    decrypted_message_bytes: Vec<u8>,
    #[diesel(sql_type = BigInt)]
    sent_at_ns: i64,
    #[diesel(sql_type = Binary)]
    sender_installation_id: Vec<u8>,
    #[diesel(sql_type = Text)]
    sender_inbox_id: String,
    #[diesel(sql_type = Integer)]
    delivery_status: i32,
    #[diesel(sql_type = Integer)]
    content_type: i32,
    #[diesel(sql_type = Integer)]
    version_major: i32,
    #[diesel(sql_type = Integer)]
    version_minor: i32,
    #[diesel(sql_type = Text)]
    authority_id: String,
    #[diesel(sql_type = Nullable<Binary>)]
    reference_id: Option<Vec<u8>>,
    #[diesel(sql_type = BigInt)]
    originator_id: i64,
    #[diesel(sql_type = BigInt)]
    sequence_id: i64,
}

#[derive(QueryableByName)]
struct Consent {
    #[diesel(sql_type = Integer)]
    entity_type: i32,
    #[diesel(sql_type = Integer)]
    state: i32,
    #[diesel(sql_type = Text)]
    entity: String,
    #[diesel(sql_type = BigInt)]
    consented_at_ns: i64,
    /// The DM id of the group a conversation row names, when it is a DM.
    #[diesel(sql_type = Nullable<Text>)]
    dm_id: Option<String>,
    #[diesel(sql_type = Bool)]
    eligible_dm: bool,
}

#[derive(QueryableByName)]
struct OwnInbox {
    #[diesel(sql_type = Text)]
    inbox_id: String,
}

#[derive(QueryableByName)]
struct Blob {
    #[diesel(sql_type = Binary)]
    value_bytes: Vec<u8>,
}

#[derive(QueryableByName)]
struct Count {
    #[diesel(sql_type = BigInt)]
    count: i64,
}

fn context_blob(conn: &mut SqliteConnection, id: &[u8]) -> Result<Option<Blob>, MigrationError> {
    Ok(diesel::sql_query(
        "SELECT value_bytes FROM openmls_key_value WHERE key_bytes = ? AND version = 1 AND typeof(value_bytes) = 'blob' AND length(value_bytes) <= ?",
    )
    .bind::<Binary, _>(crate::metadata::context_key(id))
    .bind::<BigInt, _>(crate::metadata::MAX_CONTEXT_BYTES as i64)
    .get_result::<Blob>(conn)
    .optional()?)
}

fn invalid(reason: &'static str) -> MigrationError {
    MigrationError::RecordRead(RecordError::Invalid(reason))
}

// implements: MIG-001, MIG-006, MIG-007
pub(crate) fn export(
    conn: &mut SqliteConnection,
    archive_path: String,
    mut emit: impl FnMut(Element) -> Result<(), MigrationError>,
) -> Result<MigrationReport, MigrationError> {
    let mut report = MigrationReport {
        archive_path,
        group_count: 0,
        message_count: 0,
        consent_count: 0,
    };
    emit(Element::Metadata(BackupMetadataSave {
        elements: vec![1, 2],
        exported_at_ns: xmtp_common::time::now_ns(),
        start_ns: None,
        end_ns: None,
    }))?;
    let malformed = diesel::sql_query("SELECT count(*) AS count FROM groups WHERE conversation_type IS NULL OR membership_state IS NULL OR (conversation_type NOT IN (3,4) AND membership_state != 4 AND (typeof(id) != 'blob' OR length(id) != 16 OR conversation_type NOT IN (1,2) OR membership_state NOT IN (1,2,3,5)))").get_result::<Count>(conn)?;
    if malformed.count != 0 {
        return Err(invalid("invalid required group identity or enum"));
    }
    let oversized = diesel::sql_query(format!(
        "SELECT EXISTS(SELECT 1 {ELIGIBLE_GROUPS} AND \
         COALESCE(length(CAST(id AS BLOB)), 0) + \
         COALESCE(length(CAST(added_by_inbox_id AS BLOB)), 0) + \
         COALESCE(length(CAST(dm_id AS BLOB)), 0) + \
         COALESCE(length(CAST(paused_for_version AS BLOB)), 0) > ?) AS count"
    ))
    .bind::<BigInt, _>(MAX_ROW_BYTES)
    .get_result::<Count>(conn)?;
    if oversized.count != 0 {
        return Err(invalid("stored group row exceeds the 64 MiB byte limit"));
    }
    // Admit the original group fields before the private working
    // copy normalizes DMs. Marking self-DMs Restored reuses the existing
    // group and message eligibility filters, while still exporting consent.
    diesel::sql_query(NORMALIZE_LEGACY_DMS).execute(conn)?;
    let mut after = Vec::new();
    loop {
        let page = diesel::sql_query(format!(
            "SELECT id {ELIGIBLE_GROUPS} AND id > ? ORDER BY id LIMIT ?"
        ))
        .bind::<Binary, _>(&after)
        .bind::<BigInt, _>(GROUP_PAGE)
        .load::<GroupId>(conn)?;
        if page.is_empty() {
            break;
        }
        for id in page {
            let group = diesel::sql_query("SELECT id, created_at_ns, membership_state, installations_last_checked, added_by_inbox_id, sequence_id, rotated_at_ns, conversation_type, dm_id, last_message_ns, message_disappear_from_ns, message_disappear_in_ns, paused_for_version FROM groups WHERE id = ?")
                .bind::<Binary, _>(&id.id).get_result::<Group>(conn)?;
            if group.id.len() != 16
                || !matches!(group.membership_state, 1..=5)
                || !matches!(group.conversation_type, 1 | 2)
            {
                return Err(invalid("invalid required group identity or enum"));
            }
            after = group.id.clone();
            let blob = context_blob(conn, &group.id)?;
            let (metadata, mutable_metadata) = blob
                .map(|blob| crate::metadata::decode(&blob.value_bytes))
                .unwrap_or_default();
            emit(Element::Group(GroupSave {
                id: group.id,
                created_at_ns: group.created_at_ns,
                membership_state: group.membership_state,
                installations_last_checked: group.installations_last_checked,
                added_by_inbox_id: group.added_by_inbox_id,
                welcome_id: group.sequence_id,
                rotated_at_ns: group.rotated_at_ns,
                conversation_type: group.conversation_type,
                dm_id: group.dm_id,
                last_message_ns: group.last_message_ns,
                message_disappear_from_ns: group.message_disappear_from_ns,
                message_disappear_in_ns: group.message_disappear_in_ns,
                metadata,
                mutable_metadata,
                paused_for_version: group.paused_for_version,
            }))?;
            report.group_count += 1;
        }
    }
    // SQLite compares storage types before Diesel converts row values.
    let malformed_deletions = diesel::sql_query("SELECT EXISTS(SELECT 1 FROM message_deletions WHERE typeof(group_id) != 'blob' OR typeof(deleted_message_id) != 'blob' OR typeof(deleted_by_inbox_id) != 'text' OR typeof(is_super_admin_deletion) != 'integer' OR is_super_admin_deletion NOT IN (0,1)) AS count")
        .get_result::<Count>(conn)?;
    if malformed_deletions.count != 0 {
        return Err(invalid("invalid required deletion identity or Boolean"));
    }
    // A NULL expiry stays eligible and is written with expiry_known unset, which
    // imports as unknown expiry. Current group settings do not establish a historical deadline.
    let unknown_kind = diesel::sql_query("SELECT count(*) AS count FROM group_messages m LEFT JOIN groups g ON m.group_id = g.id WHERE m.expire_at_ns IS NULL AND (m.kind IS NULL OR m.kind NOT IN (1,2)) AND (g.id IS NULL OR (g.conversation_type IN (1,2) AND g.membership_state IN (1,2,3,5)))")
        .get_result::<Count>(conn)?;
    if unknown_kind.count != 0 {
        return Err(invalid("invalid required message kind"));
    }
    let orphan = diesel::sql_query("SELECT count(*) AS count FROM group_messages m LEFT JOIN groups g ON m.group_id = g.id WHERE g.id IS NULL AND m.kind = 1 AND m.expire_at_ns IS NULL")
            .get_result::<Count>(conn)?;
    if orphan.count != 0 {
        return Err(invalid("message has no required group"));
    }
    let malformed_message_identity = diesel::sql_query(format!(
        "SELECT EXISTS(SELECT 1 {ELIGIBLE_MESSAGES} AND (typeof(m.id) != 'blob' OR typeof(m.sender_inbox_id) != 'text')) AS count"
    ))
    .get_result::<Count>(conn)?;
    if malformed_message_identity.count != 0 {
        return Err(invalid("invalid required message identity type"));
    }
    // Count every retained variable field before Diesel or Prost loads it.
    // CAST counts TEXT bytes, including embedded NULs, rather than characters.
    let oversized = diesel::sql_query(format!(
        "SELECT EXISTS(SELECT 1 {ELIGIBLE_MESSAGES} AND \
         COALESCE(length(CAST(m.id AS BLOB)), 0) + \
         COALESCE(length(CAST(m.group_id AS BLOB)), 0) + \
         COALESCE(length(CAST(m.decrypted_message_bytes AS BLOB)), 0) + \
         COALESCE(length(CAST(m.sender_installation_id AS BLOB)), 0) + \
         COALESCE(length(CAST(m.sender_inbox_id AS BLOB)), 0) + \
         COALESCE(length(CAST(m.authority_id AS BLOB)), 0) + \
         COALESCE(length(CAST(m.reference_id AS BLOB)), 0) + \
         COALESCE(length(CAST({DELETED_BY} AS BLOB)), 0) > ?) AS count"
    ))
    .bind::<BigInt, _>(MAX_ROW_BYTES)
    .get_result::<Count>(conn)?;
    if oversized.count != 0 {
        return Err(invalid("stored message row exceeds the 64 MiB byte limit"));
    }
    let query = format!(
        "SELECT {DELETED_BY} AS deleted_by, m.id, m.group_id, m.decrypted_message_bytes, m.sent_at_ns, m.sender_installation_id, m.sender_inbox_id, m.delivery_status, m.content_type, m.version_major, m.version_minor, m.authority_id, m.reference_id, m.originator_id, m.sequence_id {ELIGIBLE_MESSAGES} ORDER BY m.id"
    );
    let messages = diesel::sql_query(query).load_iter::<MessageRow, DefaultLoadingMode>(conn)?;
    for message in messages {
        emit(Element::GroupMessage(message?.into_save()?))?;
        report.message_count += 1;
    }
    let oversized = diesel::sql_query(
        "SELECT EXISTS(SELECT 1 FROM consent_records WHERE \
         COALESCE(length(CAST(entity AS BLOB)), 0) > ?) AS count",
    )
    .bind::<BigInt, _>(MAX_ROW_BYTES)
    .get_result::<Count>(conn)?;
    if oversized.count != 0 {
        return Err(invalid("stored consent row exceeds the 64 MiB byte limit"));
    }
    // implements: MIG-009
    // A DM's consent names its peer. A database that never finished
    // registration has no identity row, and then every row is written as stored.
    let own = diesel::sql_query("SELECT inbox_id FROM identity LIMIT 1")
        .get_result::<OwnInbox>(conn)
        .optional()?;
    if own.is_some() {
        let oversized = diesel::sql_query(
            "SELECT EXISTS(SELECT 1 FROM groups WHERE dm_id IS NOT NULL AND \
             COALESCE(length(CAST(id AS BLOB)), 0) + length(CAST(dm_id AS BLOB)) > ?) AS count",
        )
        .bind::<BigInt, _>(MAX_ROW_BYTES)
        .get_result::<Count>(conn)?;
        if oversized.count != 0 {
            return Err(invalid("stored DM id exceeds the 64 MiB byte limit"));
        }
    }
    // Conversation rows sort first, so a peer's DM rows are known before its inbox row.
    let mut by_peer: BTreeMap<String, Vec<ConsentSave>> = BTreeMap::new();
    // Each conversation row reads its DM's id with it, so no DM is held apart.
    for consent in diesel::sql_query(
        "SELECT c.entity_type, c.state, c.entity, c.consented_at_ns, g.dm_id, \
         COALESCE(g.conversation_type = 2 AND g.membership_state IN (1, 2, 3, 5), 0) AS eligible_dm \
         FROM consent_records c LEFT JOIN groups g \
         ON c.entity_type = 1 AND g.id = unhex(c.entity) AND g.dm_id IS NOT NULL \
         ORDER BY c.entity_type, c.entity",
    )
    .load_iter::<Consent, DefaultLoadingMode>(conn)?
    {
        let consent = consent?;
        if !matches!(consent.entity_type, 1 | 2) || consent.entity.is_empty() {
            return Err(invalid("invalid required consent identity or enum"));
        }
        let entity = consent.entity.to_ascii_lowercase();
        let save = ConsentSave {
            entity_type: consent.entity_type,
            state: match consent.state {
                0 => ConsentStateSave::Unknown,
                1 => ConsentStateSave::Allowed,
                2 => ConsentStateSave::Denied,
                _ => return Err(invalid("invalid required consent state")),
            } as i32,
            entity: consent.entity,
            consented_at_ns: consent.consented_at_ns,
        };
        let peer = match (consent.entity_type, &own, &consent.dm_id) {
            (1, Some(own), Some(dm_id)) => {
                let own = &own.inbox_id;
                let peer = xmtp_archive::pre8::dm_peer(dm_id, own).or_else(|| {
                    // A valid DM now uses lowercase. Keep the historical exact
                    // lookup for other groups and malformed legacy inbox IDs.
                    let is_inbox = |id: &str| {
                        id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                    };
                    if !consent.eligible_dm || !is_inbox(own) {
                        return None;
                    }
                    xmtp_archive::pre8::dm_peer(dm_id, &own.to_ascii_lowercase())
                        .filter(|id| is_inbox(id))
                });
                peer.map(|peer| peer.to_ascii_lowercase())
            }
            (1, ..) => None,
            _ => by_peer.contains_key(&entity).then_some(entity),
        };
        match peer {
            Some(peer) => by_peer.entry(peer).or_default().push(save),
            None => {
                emit(Element::Consent(save))?;
                report.consent_count += 1;
            }
        }
    }
    for (peer, rows) in &by_peer {
        if let Some(save) = xmtp_archive::pre8::pre8_peer_consent(peer, rows) {
            emit(Element::Consent(save))?;
            report.consent_count += 1;
        }
    }
    Ok(report)
}

impl MessageRow {
    #[allow(deprecated)]
    fn into_save(self) -> Result<GroupMessageSave, MigrationError> {
        if self.id.is_empty() || self.group_id.len() != 16 || !matches!(self.delivery_status, 1..=3)
        {
            return Err(invalid(
                "invalid required message identity or delivery status",
            ));
        }
        let encoded_type = match EncodedContent::decode(self.decrypted_message_bytes.as_slice()) {
            Ok(content) => content.r#type,
            Err(error) if self.deleted_by.is_some() => {
                return Err(MigrationError::RecordRead(RecordError::Content(error)));
            }
            Err(_) => None,
        };
        let mut deleted_by = None;
        if let Some(deleter) = &self.deleted_by {
            let id = encoded_type
                .as_ref()
                .ok_or_else(|| invalid("missing deleted-message content type"))?;
            // The pinned legacy classifier uses type_id only. Authority and
            // version must not reveal history hidden by its deletion rules.
            if matches!(
                id.type_id.as_str(),
                "text"
                    | "markdown"
                    | "reply"
                    | "attachment"
                    | "remoteStaticAttachment"
                    | "transactionReference"
                    | "walletSendCalls"
                    | "multiRemoteStaticAttachment"
            ) {
                // implements: MIG-010
                deleted_by = Some(deleter.clone());
            }
        }
        // The archive also carries the type fields copied from the content, so they
        // count toward the same budget as the SQL check.
        let copied = encoded_type
            .as_ref()
            .map_or(0, |id| id.type_id.len() + id.authority_id.len());
        let retained = self.id.len()
            + self.group_id.len()
            + self.decrypted_message_bytes.len()
            + self.sender_installation_id.len()
            + self.sender_inbox_id.len()
            + self.authority_id.len()
            + self.reference_id.as_ref().map_or(0, Vec::len)
            + self.deleted_by.as_ref().map_or(0, String::len);
        if retained + copied > MAX_ROW_BYTES as usize {
            return Err(invalid("stored message row exceeds the 64 MiB byte limit"));
        }
        let mut save = GroupMessageSave {
            id: self.id,
            group_id: self.group_id,
            decrypted_message_bytes: self.decrypted_message_bytes,
            sent_at_ns: self.sent_at_ns,
            kind: 1,
            sender_installation_id: self.sender_installation_id,
            sender_inbox_id: self.sender_inbox_id,
            delivery_status: self.delivery_status,
            content_type_save: 0,
            version_major: self.version_major,
            version_minor: self.version_minor,
            authority_id: self.authority_id,
            reference_id: self.reference_id,
            sequence_id: Some(self.sequence_id),
            originator_id: Some(self.originator_id),
            content_type: legacy_content_type(self.content_type).to_owned(),
            expires_at_ns: None,
            expiry_known: None,
            deleted_by_inbox_id: None,
        };
        if let Some(id) = encoded_type {
            save.authority_id = id.authority_id;
            save.content_type = id.type_id;
            save.version_major = id.version_major as i32;
            save.version_minor = id.version_minor as i32;
        }
        // A deleted message is written as a placeholder: empty content and its
        // deleter.
        if let Some(deleter) = deleted_by {
            save.decrypted_message_bytes = Vec::new();
            save.deleted_by_inbox_id = Some(deleter);
        }
        Ok(save)
    }
}

fn legacy_content_type(value: i32) -> &'static str {
    match value {
        1 => "text",
        2 => "group_membership_change",
        3 => "group_updated",
        4 => "reaction",
        5 => "readReceipt",
        6 => "reply",
        7 => "attachment",
        8 => "remoteStaticAttachment",
        9 => "transactionReference",
        10 => "walletSendCalls",
        11 => "leave_request",
        12 => "markdown",
        13 => "actions",
        14 => "intent",
        15 => "multiRemoteStaticAttachment",
        16 => "deleteMessage",
        _ => "unknown",
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    // verifies: MIG-005
    #[xmtp_common::test(unwrap_try = true)]
    fn oversized_context_is_not_loaded() {
        let mut conn = SqliteConnection::establish(":memory:")?;
        diesel::sql_query(
            "CREATE TABLE openmls_key_value (key_bytes BLOB, version INTEGER, value_bytes BLOB)",
        )
        .execute(&mut conn)?;
        let id = [1u8; 16];
        for size in [
            crate::metadata::MAX_CONTEXT_BYTES,
            crate::metadata::MAX_CONTEXT_BYTES + 1,
        ] {
            diesel::sql_query("DELETE FROM openmls_key_value").execute(&mut conn)?;
            diesel::sql_query("INSERT INTO openmls_key_value VALUES (?, 1, zeroblob(?))")
                .bind::<Binary, _>(crate::metadata::context_key(&id))
                .bind::<BigInt, _>(size as i64)
                .execute(&mut conn)?;
            let result = context_blob(&mut conn, &id)?;
            if size <= crate::metadata::MAX_CONTEXT_BYTES {
                assert_eq!(result.unwrap().value_bytes.len(), size);
            } else {
                assert!(
                    result.is_none(),
                    "oversized context reached the Rust row decoder"
                );
            }
        }
    }
}
