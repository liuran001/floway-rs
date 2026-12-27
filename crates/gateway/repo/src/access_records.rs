//! Access records. Port of `SqlAccessRecordsRepo` in `gateway/repo/src/sql.ts`.

use floway_gateway_access_control::{
    AccessPrincipal, AccessRecord, AccessRecordConflictError, AccessRecordInput, AccessResolver, AccessScope,
    UpstreamGroups, access_scope_key, canonical_access_scope, parse_access_values, same_model_order_boundary,
    validate_access_record_input,
};
use rusqlite::params;

use crate::ctx::Ctx;
use crate::row::Row;

const ACCESS_RECORD_COLUMNS: &str =
    "id, principal_type, principal_id, scope_json, sort_order, values_json, created_at, updated_at";

struct AccessRecordRow {
    id: i64,
    principal_type: String,
    principal_id: i64,
    scope_json: String,
    sort_order: i64,
    values_json: String,
    created_at: String,
    updated_at: String,
}

fn read_row(row: &Row<'_>) -> rusqlite::Result<AccessRecordRow> {
    Ok(AccessRecordRow {
        id: row.get("id")?,
        principal_type: row.get("principal_type")?,
        principal_id: row.get("principal_id")?,
        scope_json: row.get("scope_json")?,
        sort_order: row.get("sort_order")?,
        values_json: row.get("values_json")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn parse_access_record(row: AccessRecordRow) -> anyhow::Result<AccessRecord> {
    let principal = match row.principal_type.as_str() {
        "user" => AccessPrincipal::User { id: row.principal_id },
        "group" => AccessPrincipal::Group { id: row.principal_id },
        other => anyhow::bail!("Unknown access principal type {other}"),
    };
    let scope: AccessScope = serde_json::from_str(&row.scope_json)?;
    let values: serde_json::Value = serde_json::from_str(&row.values_json)?;
    let serde_json::Value::Object(values) = values else {
        anyhow::bail!("access_records.values_json is not an object for id={}", row.id);
    };
    let values = parse_access_values(&scope, row.sort_order, &values)?;
    Ok(AccessRecord {
        id: row.id,
        principal,
        scope,
        sort_order: row.sort_order,
        values,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn parse_all(rows: Vec<AccessRecordRow>) -> anyhow::Result<Vec<AccessRecord>> {
    rows.into_iter().map(parse_access_record).collect()
}

pub struct AccessRecords<'c>(pub(crate) Ctx<'c>);

impl AccessRecords<'_> {
    fn assert_order_available(
        &self,
        input: &AccessRecordInput,
        existing: &[AccessRecord],
        excluding_id: Option<i64>,
    ) -> Result<(), AccessRecordConflictError> {
        let key = access_scope_key(&input.scope);
        if existing
            .iter()
            .any(|record| Some(record.id) != excluding_id && access_scope_key(&record.scope) == key)
        {
            return Err(AccessRecordConflictError(
                "Access record already exists for this principal and scope".to_owned(),
            ));
        }
        let duplicate_order = existing.iter().any(|record| {
            Some(record.id) != excluding_id
                && record.scope.is_ordered_with(&input.scope)
                && record.sort_order == input.sort_order
        });
        if duplicate_order {
            return Err(AccessRecordConflictError(format!(
                "Access record sortOrder {} is already used at this scope level",
                input.sort_order
            )));
        }
        Ok(())
    }

    /// The rules of a user and of the groups they are in.
    pub fn list_by_user(&self, user_id: i64) -> anyhow::Result<Vec<AccessRecord>> {
        let groups = self.0.groups().list_ids_by_user_id(user_id)?;
        let mut principals = vec![AccessPrincipal::User { id: user_id }];
        principals.extend(groups.into_iter().map(|id| AccessPrincipal::Group { id }));
        self.list_by_principals(&principals)
    }

    /// The groups of upstreams, if one of `records` is about such a group.
    pub fn upstream_groups_for(&self, records: &[AccessRecord]) -> anyhow::Result<UpstreamGroups> {
        let is_needed = records.iter().any(|record| record.scope.upstream_group_id().is_some());
        match is_needed {
            true => self.0.upstream_groups().by_upstream(),
            false => Ok(UpstreamGroups::new()),
        }
    }

    pub fn resolver(&self, records: Vec<AccessRecord>) -> anyhow::Result<AccessResolver> {
        let groups = self.upstream_groups_for(&records)?;
        Ok(AccessResolver::new(records, groups)?)
    }

    pub fn list(&self) -> anyhow::Result<Vec<AccessRecord>> {
        parse_all(self.0.all(
            &format!(
                "SELECT {ACCESS_RECORD_COLUMNS} FROM access_records ORDER BY principal_type, principal_id, sort_order, id"
            ),
            [],
            read_row,
        )?)
    }

    pub fn get_by_id(&self, id: i64) -> anyhow::Result<Option<AccessRecord>> {
        self.0
            .first(
                &format!("SELECT {ACCESS_RECORD_COLUMNS} FROM access_records WHERE id = ?"),
                [id],
                read_row,
            )?
            .map(parse_access_record)
            .transpose()
    }

    pub fn list_by_principal(&self, principal: &AccessPrincipal) -> anyhow::Result<Vec<AccessRecord>> {
        self.list_by_principals(std::slice::from_ref(principal))
    }

    pub fn list_by_principals(&self, principals: &[AccessPrincipal]) -> anyhow::Result<Vec<AccessRecord>> {
        if principals.is_empty() {
            return Ok(Vec::new());
        }
        parse_all(self.0.all(
            &format!(
                "WITH wanted(principal_type, principal_id) AS MATERIALIZED (
         SELECT json_extract(value, '$.kind'), CAST(json_extract(value, '$.id') AS INTEGER)
         FROM json_each(?)
       )
       SELECT {ACCESS_RECORD_COLUMNS} FROM access_records
       JOIN wanted USING (principal_type, principal_id)
       ORDER BY principal_type, principal_id, sort_order, id"
            ),
            [serde_json::to_string(principals)?],
            read_row,
        )?)
    }

    /// The place after every rule there is.
    pub fn next_sort_order(&self) -> anyhow::Result<i64> {
        let next = self.0.first(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 AS next FROM access_records",
            [],
            |row| row.get::<_, i64>("next"),
        )?;
        Ok(next.unwrap_or_default())
    }

    pub fn save(&self, input: &AccessRecordInput) -> anyhow::Result<AccessRecord> {
        validate_access_record_input(input)?;
        let scope = canonical_access_scope(&input.scope);
        let existing = self.list_by_principal(&input.principal)?;
        let scope_key = access_scope_key(&scope);
        let current = existing
            .iter()
            .find(|record| access_scope_key(&record.scope) == scope_key);
        let next = AccessRecordInput {
            scope: scope.clone(),
            ..input.clone()
        };
        self.assert_order_available(&next, &existing, current.map(|r| r.id))?;
        let now = self.0.now_iso();
        let row = self
            .0
            .first(
                &format!(
                    "INSERT INTO access_records (principal_type, principal_id, scope_json, scope_key, sort_order, values_json, created_at, updated_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT (principal_type, principal_id, scope_key) DO UPDATE SET
         scope_json = excluded.scope_json,
         sort_order = excluded.sort_order,
         values_json = excluded.values_json,
         updated_at = excluded.updated_at
       RETURNING {ACCESS_RECORD_COLUMNS}"
                ),
                params![
                    input.principal.kind(),
                    input.principal.id(),
                    serde_json::to_string(&scope)?,
                    scope_key,
                    input.sort_order,
                    serde_json::to_string(&input.values)?,
                    now,
                    now,
                ],
                read_row,
            )?
            .ok_or_else(|| anyhow::anyhow!("accessRecords.save: write returned no rows"))?;
        parse_access_record(row)
    }

    pub fn replace(&self, id: i64, input: &AccessRecordInput) -> anyhow::Result<Option<AccessRecord>> {
        validate_access_record_input(input)?;
        let Some(current) = self.get_by_id(id)? else {
            return Ok(None);
        };
        let sort_order = if same_model_order_boundary(&current.input(), input) {
            current.sort_order
        } else {
            input.sort_order
        };
        let next = AccessRecordInput {
            scope: canonical_access_scope(&input.scope),
            ..input.clone()
        };
        self.assert_order_available(
            &AccessRecordInput {
                sort_order,
                ..next.clone()
            },
            &self.list_by_principal(&input.principal)?,
            Some(id),
        )?;
        let (model_kind, model_owner) = match &input.scope {
            AccessScope::UpstreamModel { upstream_id, .. } => (Some("upstreamModel"), Some(upstream_id)),
            AccessScope::UpstreamGroupModel { upstream_group_id, .. } => {
                (Some("upstreamGroupModel"), Some(upstream_group_id))
            }
            _ => (None, None),
        };
        // An edit must not undo a drag committed while its dialog was open:
        // the surviving rank is read from the row again at the write.
        self.0
            .first(
                &format!(
                    "UPDATE access_records SET
         principal_type = ?, principal_id = ?, scope_json = ?, scope_key = ?,
         sort_order = CASE
           WHEN principal_type = ? AND principal_id = ?
             AND json_extract(scope_json, '$.kind') = ?
             AND coalesce(json_extract(scope_json, '$.upstreamId'), json_extract(scope_json, '$.upstreamGroupId')) = ?
           THEN sort_order ELSE ? END,
         values_json = ?, updated_at = ?
       WHERE id = ?
       RETURNING {ACCESS_RECORD_COLUMNS}"
                ),
                params![
                    input.principal.kind(),
                    input.principal.id(),
                    serde_json::to_string(&next.scope)?,
                    access_scope_key(&next.scope),
                    input.principal.kind(),
                    input.principal.id(),
                    model_kind,
                    model_owner,
                    sort_order,
                    serde_json::to_string(&input.values)?,
                    self.0.now_iso(),
                    id,
                ],
                read_row,
            )?
            .map(parse_access_record)
            .transpose()
    }

    /// One guarded statement rewrites every rank of the rules about models of
    /// the upstream or group that `boundary` is about, or none when
    /// `expected_ids` is no longer their current order.
    pub fn reorder_model(
        &self,
        boundary: &AccessScope,
        expected_ids: &[i64],
        ids: &[i64],
    ) -> anyhow::Result<Option<Vec<AccessRecord>>> {
        let owner = match boundary {
            AccessScope::UpstreamModel { upstream_id, .. } => upstream_id,
            AccessScope::UpstreamGroupModel { upstream_group_id, .. } => upstream_group_id,
            _ => return Ok(None),
        };
        let rows = self.0.all(
            &format!(
                "WITH current_ids AS MATERIALIZED (
         SELECT id FROM access_records
         WHERE json_extract(scope_json, '$.kind') = ?
           AND coalesce(json_extract(scope_json, '$.upstreamId'), json_extract(scope_json, '$.upstreamGroupId')) = ?
         ORDER BY sort_order, id
       ), valid_order AS MATERIALIZED (
         SELECT json_group_array(id) = ? AS valid FROM current_ids
       ), ranks AS (
         SELECT CAST(value AS INTEGER) AS id, CAST(key AS INTEGER) AS rank FROM json_each(?)
       )
       UPDATE access_records SET
         sort_order = (SELECT rank FROM ranks WHERE ranks.id = access_records.id), updated_at = ?
       WHERE id IN (SELECT id FROM current_ids) AND (SELECT valid FROM valid_order)
       RETURNING {ACCESS_RECORD_COLUMNS}"
            ),
            params![
                boundary.kind(),
                owner,
                serde_json::to_string(expected_ids)?,
                serde_json::to_string(ids)?,
                self.0.now_iso()
            ],
            read_row,
        )?;
        if rows.is_empty() {
            return Ok(None);
        }
        parse_all(rows).map(Some)
    }

    pub fn delete(&self, id: i64) -> anyhow::Result<bool> {
        Ok(self.0.run("DELETE FROM access_records WHERE id = ?", [id])? > 0)
    }

    pub fn delete_by_principal(&self, principal: &AccessPrincipal) -> anyhow::Result<i64> {
        self.0.run(
            "DELETE FROM access_records WHERE principal_type = ? AND principal_id = ?",
            params![principal.kind(), principal.id()],
        )
    }

    /// Forgets the rules about a group of upstreams that is no more.
    pub fn delete_by_upstream_group(&self, upstream_group_id: &str) -> anyhow::Result<i64> {
        self.0.run(
            "DELETE FROM access_records WHERE json_extract(scope_json, '$.upstreamGroupId') = ?",
            [upstream_group_id],
        )
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM access_records", [])?;
        Ok(())
    }
}
