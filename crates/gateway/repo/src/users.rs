//! Users and groups. Port of `SqlUsersRepo` and `SqlGroupsRepo` in
//! `gateway/repo/src/sql.ts`.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::row::Row;

/// The admin the first migration creates, whom `ADMIN_KEY` signs in.
pub const SEED_ADMIN_USER_ID: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: i64,
    pub username: String,
    /// `None` = the row is not a credential: sign-in is only possible via the
    /// blank-username `/auth/login` path.
    pub password_hash: Option<String>,
    pub is_admin: bool,
    /// Absent means enabled; `false` blocks dashboard sign-in, sessions, and
    /// API key requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub created_at: String,
    pub deleted_at: Option<String>,
    /// Legacy password hashes and admin-forced resets require a new password
    /// before the dashboard can be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_change_required: Option<bool>,
}

/// `Omit<User, 'id'>`: the template `createNewUser` allocates an id for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewUser {
    pub username: String,
    pub password_hash: Option<String>,
    pub is_admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub created_at: String,
    pub deleted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_change_required: Option<bool>,
}

const USER_COLUMNS: &str =
    "id, username, password_hash, is_admin, enabled, created_at, deleted_at, password_change_required";

fn to_user(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get("id")?,
        username: row.get("username")?,
        password_hash: row.get("password_hash")?,
        is_admin: row.get::<_, i64>("is_admin")? == 1,
        enabled: Some(row.get::<_, Option<i64>>("enabled")? != Some(0)),
        created_at: row.get("created_at")?,
        deleted_at: row.get("deleted_at")?,
        password_change_required: Some(row.get::<_, Option<i64>>("password_change_required")? == Some(1)),
    })
}

pub struct Users<'c>(pub(crate) Ctx<'c>);

impl Users<'_> {
    pub fn list(&self) -> anyhow::Result<Vec<User>> {
        self.0.all(
            &format!("SELECT {USER_COLUMNS} FROM users WHERE deleted_at IS NULL ORDER BY id"),
            [],
            to_user,
        )
    }

    pub fn list_including_deleted(&self) -> anyhow::Result<Vec<User>> {
        self.0
            .all(&format!("SELECT {USER_COLUMNS} FROM users ORDER BY id"), [], to_user)
    }

    pub fn get_by_id(&self, id: i64) -> anyhow::Result<Option<User>> {
        self.0.first(
            &format!("SELECT {USER_COLUMNS} FROM users WHERE id = ? AND deleted_at IS NULL"),
            [id],
            to_user,
        )
    }

    pub fn find_by_username(&self, username: &str) -> anyhow::Result<Option<User>> {
        self.0.first(
            &format!("SELECT {USER_COLUMNS} FROM users WHERE username = ? AND deleted_at IS NULL"),
            [username],
            to_user,
        )
    }

    /// Allocates `id = MAX(id) + 1` inside the INSERT so concurrent creates
    /// pick distinct ids.
    pub fn create_new_user(&self, template: &NewUser) -> anyhow::Result<User> {
        let enabled = template.enabled != Some(false);
        let id = self.0.first(
            "INSERT INTO users (id, username, password_hash, is_admin, enabled, created_at, deleted_at, password_change_required)
             SELECT COALESCE(MAX(id), 0) + 1, ?, ?, ?, ?, ?, ?, ? FROM users
             RETURNING id",
            params![
                template.username,
                template.password_hash,
                i64::from(template.is_admin),
                i64::from(enabled),
                template.created_at,
                template.deleted_at,
                i64::from(template.password_change_required == Some(true)),
            ],
            |row| row.get::<_, i64>("id"),
        )?
        .ok_or_else(|| anyhow::anyhow!("createNewUser: insert returned no rows"))?;
        Ok(User {
            id,
            username: template.username.clone(),
            password_hash: template.password_hash.clone(),
            is_admin: template.is_admin,
            enabled: Some(enabled),
            created_at: template.created_at.clone(),
            deleted_at: template.deleted_at.clone(),
            password_change_required: template.password_change_required,
        })
    }

    /// Fails when the username is taken by another active row, so a
    /// duplicate-username race surfaces instead of overwriting state.
    pub fn save(&self, user: &User, group_ids: Option<&[i64]>) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0.run(
                &format!(
                    "INSERT INTO users ({USER_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT (id) DO UPDATE SET
                       username = excluded.username,
                       password_hash = excluded.password_hash,
                       is_admin = excluded.is_admin,
                       enabled = excluded.enabled,
                       deleted_at = excluded.deleted_at,
                       password_change_required = excluded.password_change_required"
                ),
                params![
                    user.id,
                    user.username,
                    user.password_hash,
                    i64::from(user.is_admin),
                    i64::from(user.enabled != Some(false)),
                    user.created_at,
                    user.deleted_at,
                    i64::from(user.password_change_required == Some(true)),
                ],
            )?;
            if let Some(group_ids) = group_ids {
                user_group_statements(&self.0, user.id, group_ids)?;
            }
            Ok(())
        })
    }

    pub fn soft_delete(&self, id: i64) -> anyhow::Result<bool> {
        let n = self.0.run(
            "UPDATE users SET deleted_at = ? WHERE id = ? AND deleted_at IS NULL",
            params![self.0.now_iso(), id],
        )?;
        Ok(n > 0)
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM users", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: i64,
    pub name: String,
    pub hue: i64,
    pub created_at: String,
    pub deleted_at: Option<String>,
}

/// `GroupWithMembers`: a group and its member user ids, as backups carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupWithMembers {
    #[serde(flatten)]
    pub group: Group,
    pub member_ids: Vec<i64>,
}

const GROUP_COLUMNS: &str = "id, name, hue, created_at, deleted_at";

fn to_group(row: &Row<'_>) -> rusqlite::Result<Group> {
    Ok(Group {
        id: row.get("id")?,
        name: row.get("name")?,
        hue: row.get("hue")?,
        created_at: row.get("created_at")?,
        deleted_at: row.get("deleted_at")?,
    })
}

fn json_ids(ids: &[i64]) -> String {
    serde_json::to_string(ids).expect("integer list serializes")
}

fn user_group_statements(ctx: &Ctx<'_>, user_id: i64, group_ids: &[i64]) -> anyhow::Result<()> {
    let ids = json_ids(group_ids);
    ctx.run(
        "DELETE FROM group_members WHERE user_id = ?
      AND group_id NOT IN (SELECT CAST(value AS INTEGER) FROM json_each(?))",
        params![user_id, ids],
    )?;
    ctx.run(
        "INSERT OR IGNORE INTO group_members (group_id, user_id, created_at)
      SELECT DISTINCT CAST(value AS INTEGER), ?, ? FROM json_each(?)",
        params![user_id, ctx.now_iso(), ids],
    )?;
    Ok(())
}

fn save_group_statement(ctx: &Ctx<'_>, group: &Group) -> anyhow::Result<()> {
    ctx.run(
        &format!(
            "INSERT INTO groups ({GROUP_COLUMNS}) VALUES (?, ?, ?, ?, ?)
   ON CONFLICT (id) DO UPDATE SET name = excluded.name, hue = excluded.hue, deleted_at = excluded.deleted_at"
        ),
        params![group.id, group.name, group.hue, group.created_at, group.deleted_at],
    )?;
    Ok(())
}

fn group_member_statements(ctx: &Ctx<'_>, group_id: i64, user_ids: &[i64]) -> anyhow::Result<()> {
    let ids = json_ids(user_ids);
    ctx.run(
        "DELETE FROM group_members WHERE group_id = ?
      AND user_id NOT IN (SELECT CAST(value AS INTEGER) FROM json_each(?))",
        params![group_id, ids],
    )?;
    ctx.run(
        "INSERT OR IGNORE INTO group_members (group_id, user_id, created_at)
      SELECT ?, CAST(value AS INTEGER), ? FROM json_each(?) GROUP BY value",
        params![group_id, ctx.now_iso(), ids],
    )?;
    Ok(())
}

/// Pairs in first-seen key order, as a JavaScript `Map` iterates.
pub type IdLists = Vec<(i64, Vec<i64>)>;

fn push_grouped(map: &mut IdLists, key: i64, value: i64) {
    match map.iter_mut().find(|(k, _)| *k == key) {
        Some((_, values)) => values.push(value),
        None => map.push((key, vec![value])),
    }
}

pub struct Groups<'c>(pub(crate) Ctx<'c>);

impl Groups<'_> {
    pub fn list(&self) -> anyhow::Result<Vec<Group>> {
        self.0.all(
            &format!("SELECT {GROUP_COLUMNS} FROM groups WHERE deleted_at IS NULL ORDER BY id"),
            [],
            to_group,
        )
    }

    pub fn list_including_deleted(&self) -> anyhow::Result<Vec<Group>> {
        self.0
            .all(&format!("SELECT {GROUP_COLUMNS} FROM groups ORDER BY id"), [], to_group)
    }

    pub fn get_by_id(&self, id: i64) -> anyhow::Result<Option<Group>> {
        self.0.first(
            &format!("SELECT {GROUP_COLUMNS} FROM groups WHERE id = ? AND deleted_at IS NULL"),
            [id],
            to_group,
        )
    }

    pub fn find_by_name(&self, name: &str) -> anyhow::Result<Option<Group>> {
        self.0.first(
            &format!("SELECT {GROUP_COLUMNS} FROM groups WHERE name = ? AND deleted_at IS NULL"),
            [name],
            to_group,
        )
    }

    pub fn create(&self, name: &str, hue: i64) -> anyhow::Result<Group> {
        self.0
            .first(
                &format!(
                    "INSERT INTO groups (id, name, hue, created_at, deleted_at)
       SELECT COALESCE(MAX(id), 0) + 1, ?, ?, ?, NULL FROM groups
       RETURNING {GROUP_COLUMNS}"
                ),
                params![name, hue, self.0.now_iso()],
                to_group,
            )?
            .ok_or_else(|| anyhow::anyhow!("groups.create: insert returned no rows"))
    }

    pub fn save(&self, group: &Group) -> anyhow::Result<()> {
        save_group_statement(&self.0, group)
    }

    /// Releases the imported ids' names inside the same transaction so renames
    /// and name swaps never depend on the order of records in the backup.
    pub fn restore(&self, groups: &[GroupWithMembers]) -> anyhow::Result<()> {
        if groups.is_empty() {
            return Ok(());
        }
        self.0.atomic(|| {
            let ids: Vec<i64> = groups.iter().map(|g| g.group.id).collect();
            self.0.run(
                "UPDATE groups SET deleted_at = ? WHERE id IN (SELECT value FROM json_each(?))",
                params![self.0.now_iso(), json_ids(&ids)],
            )?;
            for group in groups {
                save_group_statement(&self.0, &group.group)?;
                group_member_statements(&self.0, group.group.id, &group.member_ids)?;
            }
            Ok(())
        })
    }

    pub fn soft_delete(&self, id: i64) -> anyhow::Result<bool> {
        if self.get_by_id(id)?.is_none() {
            return Ok(false);
        }
        self.0.atomic(|| {
            self.0.run("DELETE FROM group_members WHERE group_id = ?", [id])?;
            self.0.run(
                "UPDATE groups SET deleted_at = ? WHERE id = ? AND deleted_at IS NULL",
                params![self.0.now_iso(), id],
            )
        })?;
        Ok(true)
    }

    pub fn list_memberships(&self) -> anyhow::Result<IdLists> {
        let rows = self.0.all(
            "SELECT group_id, user_id FROM group_members ORDER BY group_id, user_id",
            [],
            |row| Ok((row.get::<_, i64>("group_id")?, row.get::<_, i64>("user_id")?)),
        )?;
        let mut members = IdLists::new();
        for (group_id, user_id) in rows {
            push_grouped(&mut members, group_id, user_id);
        }
        Ok(members)
    }

    pub fn set_member(&self, group_id: i64, user_id: i64, included: bool) -> anyhow::Result<()> {
        if included {
            self.0.run(
                "INSERT OR IGNORE INTO group_members (group_id, user_id, created_at)
        SELECT groups.id, users.id, ? FROM groups CROSS JOIN users
        WHERE groups.id = ? AND users.id = ? AND groups.deleted_at IS NULL AND users.deleted_at IS NULL",
                params![self.0.now_iso(), group_id, user_id],
            )?;
        } else {
            self.0.run(
                "DELETE FROM group_members WHERE group_id = ? AND user_id = ?",
                [group_id, user_id],
            )?;
        }
        Ok(())
    }

    pub fn replace_user_groups(&self, user_id: i64, group_ids: &[i64]) -> anyhow::Result<()> {
        self.0.atomic(|| user_group_statements(&self.0, user_id, group_ids))
    }

    pub fn list_member_ids(&self, group_id: i64) -> anyhow::Result<Vec<i64>> {
        self.0.all(
            "SELECT user_id FROM group_members WHERE group_id = ? ORDER BY user_id",
            [group_id],
            |row| row.get("user_id"),
        )
    }

    pub fn list_ids_by_user_id(&self, user_id: i64) -> anyhow::Result<Vec<i64>> {
        self.0.all(
            "SELECT group_members.group_id
       FROM group_members JOIN groups ON groups.id = group_members.group_id
       WHERE group_members.user_id = ? AND groups.deleted_at IS NULL
       ORDER BY group_members.group_id",
            [user_id],
            |row| row.get("group_id"),
        )
    }

    pub fn list_ids_by_user_ids(&self, user_ids: &[i64]) -> anyhow::Result<IdLists> {
        let mut result = IdLists::new();
        for &id in user_ids {
            if !result.iter().any(|(k, _)| *k == id) {
                result.push((id, Vec::new()));
            }
        }
        if user_ids.is_empty() {
            return Ok(result);
        }
        let unique: Vec<i64> = result.iter().map(|(k, _)| *k).collect();
        let rows = self.0.all(
            "SELECT group_members.user_id, group_members.group_id
       FROM group_members JOIN groups ON groups.id = group_members.group_id
       WHERE group_members.user_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?))
         AND groups.deleted_at IS NULL
       ORDER BY group_members.user_id, group_members.group_id",
            [json_ids(&unique)],
            |row| Ok((row.get::<_, i64>("user_id")?, row.get::<_, i64>("group_id")?)),
        )?;
        for (user_id, group_id) in rows {
            push_grouped(&mut result, user_id, group_id);
        }
        Ok(result)
    }

    pub fn replace_members(&self, group_id: i64, user_ids: &[i64]) -> anyhow::Result<()> {
        self.0.atomic(|| group_member_statements(&self.0, group_id, user_ids))
    }

    pub fn delete_memberships_by_user_id(&self, user_id: i64) -> anyhow::Result<i64> {
        self.0.run("DELETE FROM group_members WHERE user_id = ?", [user_id])
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0.run("DELETE FROM group_members", [])?;
            self.0.run("DELETE FROM groups", [])?;
            Ok(())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMembership {
    pub group_id: i64,
    pub user_id: i64,
    pub created_at: String,
}

/// `UserDirectory`: active users, active groups and their memberships from
/// one read snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserDirectory {
    pub users: Vec<User>,
    pub groups: Vec<Group>,
    pub memberships: Vec<GroupMembership>,
}

fn json_i64(record: &serde_json::Value, key: &str) -> anyhow::Result<i64> {
    record[key]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("user directory record has no integer {key}"))
}

fn json_opt_string(record: &serde_json::Value, key: &str) -> Option<String> {
    record[key].as_str().map(str::to_owned)
}

/// `SqlRepo.readUserDirectory`: one statement gives users, groups and
/// membership the same snapshot, also while another request creates or
/// deletes a group.
pub fn read_user_directory(ctx: &Ctx<'_>) -> anyhow::Result<UserDirectory> {
    let rows = ctx.all(
        "
      SELECT 'user' AS kind, id, json_object(
        'id', id, 'username', username, 'password_hash', password_hash,
        'is_admin', is_admin, 'enabled', enabled,
        'created_at', created_at, 'deleted_at', deleted_at,
        'password_change_required', password_change_required
      ) AS record FROM users WHERE deleted_at IS NULL
      UNION ALL
      SELECT 'group' AS kind, id, json_object(
        'id', id, 'name', name, 'hue', hue, 'created_at', created_at, 'deleted_at', deleted_at
      ) AS record FROM groups WHERE deleted_at IS NULL
      UNION ALL
      SELECT 'memberships' AS kind, 0 AS id, json_group_array(json_object(
        'groupId', group_id, 'userId', user_id, 'createdAt', created_at
      )) AS record FROM (
        SELECT group_members.group_id, group_members.user_id, group_members.created_at
        FROM group_members
        JOIN groups ON groups.id = group_members.group_id
        JOIN users ON users.id = group_members.user_id
        WHERE groups.deleted_at IS NULL AND users.deleted_at IS NULL
        ORDER BY group_members.group_id, group_members.user_id
      )
      ORDER BY kind, id
    ",
        [],
        |row| Ok((row.get::<_, String>("kind")?, row.get::<_, String>("record")?)),
    )?;
    let mut directory = UserDirectory {
        users: Vec::new(),
        groups: Vec::new(),
        memberships: Vec::new(),
    };
    for (kind, record) in rows {
        let record: serde_json::Value = serde_json::from_str(&record)?;
        match kind.as_str() {
            "user" => directory.users.push(User {
                id: json_i64(&record, "id")?,
                username: json_opt_string(&record, "username").unwrap_or_default(),
                password_hash: json_opt_string(&record, "password_hash"),
                is_admin: record["is_admin"].as_i64() == Some(1),
                enabled: Some(record["enabled"].as_i64() != Some(0)),
                created_at: json_opt_string(&record, "created_at").unwrap_or_default(),
                deleted_at: json_opt_string(&record, "deleted_at"),
                password_change_required: Some(record["password_change_required"].as_i64() == Some(1)),
            }),
            "group" => directory.groups.push(Group {
                id: json_i64(&record, "id")?,
                name: json_opt_string(&record, "name").unwrap_or_default(),
                hue: json_i64(&record, "hue")?,
                created_at: json_opt_string(&record, "created_at").unwrap_or_default(),
                deleted_at: json_opt_string(&record, "deleted_at"),
            }),
            _ => directory
                .memberships
                .extend(serde_json::from_value::<Vec<GroupMembership>>(record)?),
        }
    }
    Ok(directory)
}
