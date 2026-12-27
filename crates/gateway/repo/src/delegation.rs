//! Accounts under other accounts: who is under whom, the groups that an
//! account keeps for those under it, and who may invite others. Of this server
//! only: the TypeScript one has the tables and does not read them.

use std::collections::HashSet;

use anyhow::Context as _;
use floway_gateway_access_control::{
    AccessPrincipal, AccessRecord, AccessScope, AccessValues, Authority, AuthorityLevel, ModelLimit,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::row::Row;

/// How many accounts may stand in one line.
pub const MAX_LINE: usize = 8;

/// Why an account under another one is disabled, where an administrator did not
/// do it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Hold {
    #[default]
    None,
    /// Along with the sponsor, and enabled again along with it.
    WithSponsor,
    /// By an account above, which may enable it again.
    ByAbove,
}

impl Hold {
    fn of(stored: i64) -> Self {
        match stored {
            1 => Self::WithSponsor,
            2 => Self::ByAbove,
            _ => Self::None,
        }
    }

    fn stored(self) -> i64 {
        match self {
            Self::None => 0,
            Self::WithSponsor => 1,
            Self::ByAbove => 2,
        }
    }
}

/// That an account is under another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sponsorship {
    pub user_id: i64,
    pub sponsor_id: i64,
    #[serde(default)]
    pub hold: Hold,
    /// `None`: all that the sponsor may use, as far as the rules allow.
    #[serde(default)]
    pub limit: Option<ModelLimit>,
    pub created_at: String,
}

/// A group that an account keeps for those under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupOwner {
    pub group_id: i64,
    pub owner_id: i64,
    #[serde(default)]
    pub limit: Option<ModelLimit>,
}

/// Whether, and how far, an account or the members of a group may invite
/// others. `None` limits nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationGrant {
    pub principal: AccessPrincipal,
    pub allowed: bool,
    /// How many usable codes there may be at a time.
    #[serde(default)]
    pub max_codes: Option<i64>,
    /// How often one code may be used.
    #[serde(default)]
    pub max_uses: Option<i64>,
    /// How many accounts may be under the account directly.
    #[serde(default)]
    pub max_members: Option<i64>,
    /// Of a group: whether it also holds for members under another account.
    #[serde(default)]
    pub passes_on: bool,
}

/// What an account may do about inviting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationAllowance {
    pub max_codes: Option<i64>,
    pub max_uses: Option<i64>,
    pub max_members: Option<i64>,
}

/// The larger of two limits.
fn wider(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    left.zip(right).map(|(left, right)| left.max(right))
}

fn parse_limit(stored: Option<String>) -> anyhow::Result<Option<ModelLimit>> {
    let limit = stored.map(|stored| serde_json::from_str(&stored));
    limit.transpose().context("stored model limit is malformed")
}

fn limit_json(limit: Option<&ModelLimit>) -> anyhow::Result<Option<String>> {
    Ok(limit.map(serde_json::to_string).transpose()?)
}

fn read_sponsorship(row: &Row<'_>) -> rusqlite::Result<(Sponsorship, Option<String>)> {
    let sponsorship = Sponsorship {
        user_id: row.get("user_id")?,
        sponsor_id: row.get("sponsor_id")?,
        hold: Hold::of(row.get("suspended")?),
        limit: None,
        created_at: row.get("created_at")?,
    };
    Ok((sponsorship, row.get("limit_json")?))
}

fn read_owner(row: &Row<'_>) -> rusqlite::Result<(GroupOwner, Option<String>)> {
    let owner = GroupOwner {
        group_id: row.get("group_id")?,
        owner_id: row.get("owner_id")?,
        limit: None,
    };
    Ok((owner, row.get("limit_json")?))
}

fn read_grant(row: &Row<'_>) -> rusqlite::Result<InvitationGrant> {
    let id = row.get("principal_id")?;
    Ok(InvitationGrant {
        principal: match &*row.get::<_, String>("principal_type")? {
            "group" => AccessPrincipal::Group { id },
            _ => AccessPrincipal::User { id },
        },
        allowed: row.get::<_, i64>("allowed")? == 1,
        max_codes: row.get("max_codes")?,
        max_uses: row.get("max_uses")?,
        max_members: row.get("max_members")?,
        passes_on: row.get::<_, i64>("passes_on")? == 1,
    })
}

fn with_limit<T>((mut row, limit): (T, Option<String>), set: fn(&mut T, Option<ModelLimit>)) -> anyhow::Result<T> {
    set(&mut row, parse_limit(limit)?);
    Ok(row)
}

fn json_ids(ids: impl IntoIterator<Item = i64>) -> String {
    serde_json::Value::from_iter(ids).to_string()
}

const SPONSORSHIPS: &str = "SELECT user_id, sponsor_id, suspended, limit_json, created_at FROM user_sponsors";
const OWNERS: &str = "SELECT group_owners.group_id, owner_id, limit_json
     FROM group_owners JOIN groups ON groups.id = group_owners.group_id AND groups.deleted_at IS NULL";
const GRANTS: &str =
    "SELECT principal_type, principal_id, allowed, max_codes, max_uses, max_members, passes_on FROM invitation_grants";

pub struct Delegation<'c>(pub(crate) Ctx<'c>);

impl Delegation<'_> {
    pub fn sponsorships(&self) -> anyhow::Result<Vec<Sponsorship>> {
        let rows = self
            .0
            .all(&format!("{SPONSORSHIPS} ORDER BY user_id"), [], read_sponsorship)?;
        rows.into_iter()
            .map(|row| with_limit(row, |row, limit| row.limit = limit))
            .collect()
    }

    pub fn sponsorship(&self, user_id: i64) -> anyhow::Result<Option<Sponsorship>> {
        let row = self.0.first(
            &format!("{SPONSORSHIPS} WHERE user_id = ?"),
            [user_id],
            read_sponsorship,
        )?;
        row.map(|row| with_limit(row, |row, limit| row.limit = limit))
            .transpose()
    }

    pub fn save_sponsorship(&self, sponsorship: &Sponsorship) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO user_sponsors (user_id, sponsor_id, suspended, limit_json, created_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (user_id) DO UPDATE SET
               sponsor_id = excluded.sponsor_id, suspended = excluded.suspended, limit_json = excluded.limit_json",
            params![
                sponsorship.user_id,
                sponsorship.sponsor_id,
                sponsorship.hold.stored(),
                limit_json(sponsorship.limit.as_ref())?,
                sponsorship.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_sponsorship(&self, user_id: i64) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_sponsors WHERE user_id = ?", [user_id])?;
        Ok(())
    }

    /// Those above an account, the nearest first.
    pub fn above(&self, user_id: i64) -> anyhow::Result<Vec<i64>> {
        let mut above = Vec::new();
        let mut next = user_id;
        loop {
            let sponsor = "SELECT sponsor_id FROM user_sponsors WHERE user_id = ?";
            let sponsor = self.0.first(sponsor, [next], |row| row.get::<_, i64>("sponsor_id"))?;
            match sponsor {
                // No save makes a circle, but one must not hang a request.
                Some(sponsor) if sponsor != user_id && !above.contains(&sponsor) => above.push(sponsor),
                _ => return Ok(above),
            }
            next = *above.last().expect("just added");
        }
    }

    /// All those below an account, near or far, those above others first.
    /// Without administrators and those below them, and without the ones that
    /// were deleted.
    pub fn below(&self, user_id: i64) -> anyhow::Result<Vec<i64>> {
        self.0.all(
            "WITH RECURSIVE below (id, depth) AS (
               SELECT user_id, 1 FROM user_sponsors JOIN users ON users.id = user_id
               WHERE sponsor_id = ?1 AND is_admin = 0
               UNION
               SELECT user_sponsors.user_id, below.depth + 1
               FROM user_sponsors JOIN below ON user_sponsors.sponsor_id = below.id
               JOIN users ON users.id = user_sponsors.user_id
               WHERE below.depth < 64 AND is_admin = 0
             )
             SELECT below.id FROM below JOIN users ON users.id = below.id
             WHERE users.deleted_at IS NULL AND below.id <> ?1 GROUP BY below.id ORDER BY MIN(below.depth), below.id",
            [user_id],
            |row| row.get("id"),
        )
    }

    pub fn directly_below(&self, user_id: i64) -> anyhow::Result<Vec<i64>> {
        self.0.all(
            "SELECT user_sponsors.user_id AS id FROM user_sponsors JOIN users ON users.id = user_sponsors.user_id
             WHERE sponsor_id = ? AND is_admin = 0 AND users.deleted_at IS NULL ORDER BY users.id",
            [user_id],
            |row| row.get("id"),
        )
    }

    /// Of the groups that were not deleted.
    pub fn group_owners(&self) -> anyhow::Result<Vec<GroupOwner>> {
        let rows = self
            .0
            .all(&format!("{OWNERS} ORDER BY group_owners.group_id"), [], read_owner)?;
        rows.into_iter()
            .map(|row| with_limit(row, |row, limit| row.limit = limit))
            .collect()
    }

    pub fn group_owner(&self, group_id: i64) -> anyhow::Result<Option<GroupOwner>> {
        let row = self.0.first(
            &format!("{OWNERS} WHERE group_owners.group_id = ?"),
            [group_id],
            read_owner,
        )?;
        row.map(|row| with_limit(row, |row, limit| row.limit = limit))
            .transpose()
    }

    pub fn save_group_owner(&self, owner: &GroupOwner) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO group_owners (group_id, owner_id, limit_json) VALUES (?, ?, ?)
             ON CONFLICT (group_id) DO UPDATE SET owner_id = excluded.owner_id, limit_json = excluded.limit_json",
            params![owner.group_id, owner.owner_id, limit_json(owner.limit.as_ref())?],
        )?;
        Ok(())
    }

    pub fn delete_group_owner(&self, group_id: i64) -> anyhow::Result<()> {
        self.0.run("DELETE FROM group_owners WHERE group_id = ?", [group_id])?;
        Ok(())
    }

    /// Takes `user_id` and those below out of the groups whose owners are no
    /// longer above them.
    pub fn leave_groups_of_others(&self, user_id: i64) -> anyhow::Result<()> {
        let owners = self.group_owners()?;
        for id in std::iter::once(user_id).chain(self.below(user_id)?) {
            let above = self.above(id)?;
            for group in self.0.groups().list_ids_by_user_id(id)? {
                let mut owners = owners.iter();
                if owners.any(|owner| owner.group_id == group && !above.contains(&owner.owner_id)) {
                    self.0.groups().set_member(group, id, false)?;
                }
            }
        }
        Ok(())
    }

    pub fn grants(&self) -> anyhow::Result<Vec<InvitationGrant>> {
        let order = "ORDER BY principal_type, principal_id";
        self.0.all(&format!("{GRANTS} {order}"), [], read_grant)
    }

    pub fn save_grant(&self, grant: &InvitationGrant) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO invitation_grants
               (principal_type, principal_id, allowed, max_codes, max_uses, max_members, passes_on)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (principal_type, principal_id) DO UPDATE SET
               allowed = excluded.allowed, max_codes = excluded.max_codes, max_uses = excluded.max_uses,
               max_members = excluded.max_members, passes_on = excluded.passes_on",
            params![
                grant.principal.kind(),
                grant.principal.id(),
                i64::from(grant.allowed),
                grant.max_codes,
                grant.max_uses,
                grant.max_members,
                i64::from(grant.passes_on),
            ],
        )?;
        Ok(())
    }

    pub fn delete_grant(&self, principal: &AccessPrincipal) -> anyhow::Result<bool> {
        let deleted = self.0.run(
            "DELETE FROM invitation_grants WHERE principal_type = ? AND principal_id = ?",
            params![principal.kind(), principal.id()],
        )?;
        Ok(deleted > 0)
    }

    /// What the account may do about inviting, `None` if nothing. A grant of
    /// its own decides; without one, those of its groups add up.
    pub fn allowance(&self, user_id: i64) -> anyhow::Result<Option<InvitationAllowance>> {
        let grants = self.grants()?;
        let allowance = |grant: &InvitationGrant| InvitationAllowance {
            max_codes: grant.max_codes,
            max_uses: grant.max_uses,
            max_members: grant.max_members,
        };
        let own = AccessPrincipal::User { id: user_id };
        if let Some(own) = grants.iter().find(|grant| grant.principal == own) {
            return Ok(own.allowed.then(|| allowance(own)));
        }
        let groups = self.0.groups().list_ids_by_user_id(user_id)?;
        let is_below = self.sponsorship(user_id)?.is_some();
        let of_groups = grants.iter().filter(|grant| {
            let AccessPrincipal::Group { id } = grant.principal else {
                return false;
            };
            grant.allowed && groups.contains(&id) && (grant.passes_on || !is_below)
        });
        Ok(of_groups.map(allowance).reduce(|left, right| InvitationAllowance {
            max_codes: wider(left.max_codes, right.max_codes),
            max_uses: wider(left.max_uses, right.max_uses),
            max_members: wider(left.max_members, right.max_members),
        }))
    }

    /// What `user_id` may do, and those above up to the first administrator.
    pub fn authority(&self, user_id: i64) -> anyhow::Result<Authority> {
        self.authority_without(user_id, None)
    }

    /// The same without one rule of the account or its groups.
    pub fn authority_without(&self, user_id: i64, rule: Option<i64>) -> anyhow::Result<Authority> {
        let mut line = vec![user_id];
        line.extend(self.above(user_id)?);
        let administrators = self.administrators(&line)?;
        let mut levels = Vec::new();
        for (at, &id) in line.iter().enumerate() {
            if at > 0 && administrators.contains(&id) {
                break;
            }
            levels.push(self.level(id, &line[at + 1..], rule.filter(|_| at == 0))?);
        }
        Ok(Authority(levels))
    }

    /// What the rules about a group give, and what holds its owner back.
    pub fn authority_of_group(&self, group_id: i64, rule: Option<i64>) -> anyhow::Result<Authority> {
        let mut records = self
            .0
            .access_records()
            .list_by_principal(&AccessPrincipal::Group { id: group_id })?;
        records.retain(|record| Some(record.id) != rule);
        let Some(owner) = self.group_owner(group_id)? else {
            return Ok(Authority(vec![AuthorityLevel {
                user_id: None,
                resolver: self.0.access_records().resolver(records)?,
                limits: Vec::new(),
            }]));
        };
        add_default(&mut records, group_id);
        let mut levels = vec![AuthorityLevel {
            user_id: None,
            resolver: self.0.access_records().resolver(records)?,
            limits: vec![owner.limit],
        }];
        if !self.administrators(&[owner.owner_id])?.contains(&owner.owner_id) {
            levels.extend(self.authority(owner.owner_id)?.0);
        }
        Ok(Authority(levels))
    }

    fn administrators(&self, ids: &[i64]) -> anyhow::Result<HashSet<i64>> {
        let ids = self.0.all(
            "SELECT id FROM users WHERE is_admin = 1 AND deleted_at IS NULL
               AND id IN (SELECT CAST(value AS INTEGER) FROM json_each(?))",
            [json_ids(ids.iter().copied())],
            |row| row.get("id"),
        )?;
        Ok(ids.into_iter().collect())
    }

    fn level(&self, user_id: i64, above: &[i64], rule: Option<i64>) -> anyhow::Result<AuthorityLevel> {
        let mut records = self.0.access_records().list_by_user(user_id)?;
        records.retain(|record| Some(record.id) != rule);
        let mut limits = Vec::new();
        if !above.is_empty() {
            let sql = format!(
                "{OWNERS} JOIN group_members ON group_members.group_id = group_owners.group_id AND user_id = ?
                 WHERE owner_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?))"
            );
            let params = params![user_id, json_ids(above.iter().copied())];
            for row in self.0.all(&sql, params, read_owner)? {
                let owner = with_limit(row, |row, limit| row.limit = limit)?;
                add_default(&mut records, owner.group_id);
                limits.push(owner.limit);
            }
            // What is said of the account itself comes before what is of its groups.
            let sponsorship = self.sponsorship(user_id)?;
            if let Some(limit) = sponsorship.and_then(|sponsorship| sponsorship.limit) {
                limits = vec![Some(limit)];
            }
        }
        Ok(AuthorityLevel {
            user_id: Some(user_id),
            resolver: self.0.access_records().resolver(records)?,
            limits,
        })
    }

    /// Also the codes that accounts made, which are nobody's after that.
    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run(
            "DELETE FROM invitation_codes WHERE id IN (SELECT invitation_code_id FROM invitation_code_owners)",
            [],
        )?;
        self.0.run("DELETE FROM user_sponsors", [])?;
        self.0.run("DELETE FROM group_owners", [])?;
        self.0.run("DELETE FROM invitation_grants", [])?;
        Ok(())
    }
}

/// Members of a group with an owner may use models unless a rule about the
/// group says otherwise. This is no stored rule: the TypeScript server, which
/// knows no owners, would give it to them without the bounds of the owner.
fn add_default(records: &mut Vec<AccessRecord>, group_id: i64) {
    let principal = AccessPrincipal::Group { id: group_id };
    let says = |record: &AccessRecord| {
        record.principal == principal && record.scope == AccessScope::Upstreams && record.values.model_use.is_some()
    };
    if records.iter().any(says) {
        return;
    }
    records.push(AccessRecord {
        id: DEFAULT_RULE_ID,
        principal,
        scope: AccessScope::Upstreams,
        sort_order: 0,
        values: AccessValues {
            model_use: Some(true),
            ..AccessValues::default()
        },
        created_at: String::new(),
        updated_at: String::new(),
    });
}

/// Stands for no stored rule.
pub const DEFAULT_RULE_ID: i64 = 0;
