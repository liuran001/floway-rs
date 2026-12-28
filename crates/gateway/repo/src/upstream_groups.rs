//! Groups of upstreams: what permission rules may speak of as of one upstream,
//! what upstreams take their configuration from, and what requests may be
//! spread over. Of this server only: the
//! TypeScript one has the tables and does not read them.

use std::collections::{HashMap, HashSet};

use floway_gateway_access_control::UpstreamGroups;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ctx::Ctx;
use crate::row::Row;

/// A part of the configuration that a group may state for its upstreams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedSection {
    /// Where the upstream is and how it is asked, without the credentials.
    Config,
    /// The models configured by hand and those switched off.
    Models,
    Prefix,
    Options,
    Proxies,
}

impl SharedSection {
    pub const ALL: [Self; 5] = [Self::Config, Self::Models, Self::Prefix, Self::Options, Self::Proxies];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Models => "models",
            Self::Prefix => "prefix",
            Self::Options => "options",
            Self::Proxies => "proxies",
        }
    }

    /// The fields of an edit of an upstream that belong to it.
    pub fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Config => &["config"],
            Self::Models => &["manual_models", "disabled_public_model_ids"],
            Self::Prefix => &["model_prefix"],
            Self::Options => &["option_overrides"],
            Self::Proxies => &["proxy_fallback_list"],
        }
    }
}

/// How a request is given to the upstreams of a group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupRouting {
    /// By their priority.
    #[default]
    Ordered,
    /// In an order drawn for each request.
    Random,
}

impl GroupRouting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ordered => "ordered",
            Self::Random => "random",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamGroup {
    pub id: String,
    pub name: String,
    pub hue: i64,
    /// Of the upstreams that may take a configuration from the group. `None`:
    /// the group states none.
    pub kind: Option<String>,
    /// The body of an edit of an upstream, with the fields that are shared.
    pub shared: Map<String, Value>,
    #[serde(default)]
    pub routing: GroupRouting,
    pub created_at: String,
    pub updated_at: String,
}

impl UpstreamGroup {
    pub fn shares(&self, section: SharedSection) -> bool {
        section.fields().iter().any(|field| self.shared.contains_key(*field))
    }

    /// What the group states for a member, without the parts that are its own.
    pub fn shared_with(&self, member: &UpstreamGroupMember) -> Map<String, Value> {
        let mut shared = self.shared.clone();
        for field in member.own_sections.iter().flat_map(|section| section.fields()) {
            shared.shift_remove(*field);
        }
        shared
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamGroupMember {
    pub upstream_id: String,
    /// The parts that the upstream does not take from the group.
    #[serde(default)]
    pub own_sections: Vec<SharedSection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamGroupWithMembers {
    #[serde(flatten)]
    pub group: UpstreamGroup,
    pub members: Vec<UpstreamGroupMember>,
}

const COLUMNS: &str = "id, name, hue, kind, shared_json, routing, created_at, updated_at";

struct GroupRow {
    group: UpstreamGroup,
    shared: String,
}

fn read(row: &Row<'_>) -> rusqlite::Result<GroupRow> {
    Ok(GroupRow {
        shared: row.get("shared_json")?,
        group: UpstreamGroup {
            id: row.get("id")?,
            name: row.get("name")?,
            hue: row.get("hue")?,
            kind: row.get("kind")?,
            shared: Map::new(),
            routing: match &*row.get::<_, String>("routing")? {
                "random" => GroupRouting::Random,
                _ => GroupRouting::Ordered,
            },
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        },
    })
}

fn parse(row: GroupRow) -> anyhow::Result<UpstreamGroup> {
    let shared = serde_json::from_str(&row.shared)
        .map_err(|error| anyhow::anyhow!("The shared configuration of {} is malformed: {error}", row.group.id))?;
    Ok(UpstreamGroup { shared, ..row.group })
}

pub struct UpstreamGroupsRepo<'c>(pub(crate) Ctx<'c>);

impl UpstreamGroupsRepo<'_> {
    pub fn list(&self) -> anyhow::Result<Vec<UpstreamGroup>> {
        let rows = self.0.all(
            &format!("SELECT {COLUMNS} FROM upstream_groups ORDER BY created_at, id"),
            [],
            read,
        )?;
        rows.into_iter().map(parse).collect()
    }

    pub fn list_with_members(&self) -> anyhow::Result<Vec<UpstreamGroupWithMembers>> {
        let mut members = self.members_by_group()?;
        let groups = self.list()?.into_iter().map(|group| UpstreamGroupWithMembers {
            members: members.remove(&group.id).unwrap_or_default(),
            group,
        });
        Ok(groups.collect())
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<UpstreamGroup>> {
        let sql = format!("SELECT {COLUMNS} FROM upstream_groups WHERE id = ?");
        self.0.first(&sql, [id], read)?.map(parse).transpose()
    }

    pub fn find_by_name(&self, name: &str) -> anyhow::Result<Option<UpstreamGroup>> {
        let sql = format!("SELECT {COLUMNS} FROM upstream_groups WHERE name = ?");
        self.0.first(&sql, [name], read)?.map(parse).transpose()
    }

    /// The group that an upstream is in, and how.
    pub fn of_upstream(&self, upstream_id: &str) -> anyhow::Result<Option<(UpstreamGroup, UpstreamGroupMember)>> {
        let sql = "SELECT group_id, own_sections_json FROM upstream_group_members WHERE upstream_id = ?";
        let row = self.0.first(sql, [upstream_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let Some((group_id, own_sections)) = row else {
            return Ok(None);
        };
        let member = UpstreamGroupMember {
            upstream_id: upstream_id.to_owned(),
            own_sections: serde_json::from_str(&own_sections)?,
        };
        Ok(self.get(&group_id)?.map(|group| (group, member)))
    }

    /// Which group each upstream is in.
    pub fn by_upstream(&self) -> anyhow::Result<UpstreamGroups> {
        let rows = self
            .0
            .all("SELECT upstream_id, group_id FROM upstream_group_members", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        Ok(rows.into_iter().collect())
    }

    /// The groups whose upstreams take turns at random, by upstream.
    pub fn random_by_upstream(&self) -> anyhow::Result<UpstreamGroups> {
        let rows = self.0.all(
            "SELECT members.upstream_id, members.group_id
             FROM upstream_group_members AS members JOIN upstream_groups ON upstream_groups.id = members.group_id
             WHERE upstream_groups.routing = 'random'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(rows.into_iter().collect())
    }

    /// The members that are still there, in the order of the upstreams.
    fn members_by_group(&self) -> anyhow::Result<HashMap<String, Vec<UpstreamGroupMember>>> {
        let rows = self.0.all(
            "SELECT members.group_id, members.upstream_id, members.own_sections_json
             FROM upstream_group_members AS members JOIN upstreams ON upstreams.id = members.upstream_id
             ORDER BY upstreams.sort_order, upstreams.created_at, upstreams.id",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;
        let mut members: HashMap<String, Vec<UpstreamGroupMember>> = HashMap::new();
        for (group_id, upstream_id, own_sections) in rows {
            let own_sections = serde_json::from_str(&own_sections)?;
            members.entry(group_id).or_default().push(UpstreamGroupMember {
                upstream_id,
                own_sections,
            });
        }
        Ok(members)
    }

    pub fn list_members(&self, id: &str) -> anyhow::Result<Vec<UpstreamGroupMember>> {
        Ok(self.members_by_group()?.remove(id).unwrap_or_default())
    }

    /// `ids` with the upstreams of each group among them in its place. What is
    /// named twice keeps its first place. A group without upstreams, and one
    /// that is gone, stays as an id that no upstream has.
    pub fn expand(&self, ids: &[String]) -> anyhow::Result<Vec<String>> {
        let rows = self.0.all(
            "SELECT members.group_id, members.upstream_id
             FROM upstream_group_members AS members JOIN upstreams ON upstreams.id = members.upstream_id
             WHERE members.group_id IN (SELECT value FROM json_each(?))
             ORDER BY upstreams.sort_order, upstreams.created_at, upstreams.id",
            [serde_json::to_string(ids)?],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut members: HashMap<String, Vec<String>> = HashMap::new();
        for (group_id, upstream_id) in rows {
            members.entry(group_id).or_default().push(upstream_id);
        }
        let expanded = ids
            .iter()
            .flat_map(|id| members.get(id).cloned().unwrap_or_else(|| vec![id.clone()]));
        let mut known = HashSet::new();
        Ok(expanded.filter(|id| known.insert(id.clone())).collect())
    }

    pub fn save(&self, group: &UpstreamGroup) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO upstream_groups (id, name, hue, kind, shared_json, routing, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET
               name = excluded.name, hue = excluded.hue, kind = excluded.kind,
               shared_json = excluded.shared_json, routing = excluded.routing, updated_at = excluded.updated_at",
            params![
                group.id,
                group.name,
                group.hue,
                group.kind,
                serde_json::to_string(&group.shared)?,
                group.routing.as_str(),
                group.created_at,
                group.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Makes `members` those of the group, taking them out of any other.
    pub fn replace_members(&self, id: &str, members: &[UpstreamGroupMember]) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0
                .run("DELETE FROM upstream_group_members WHERE group_id = ?", [id])?;
            for member in members {
                self.set_member(id, member)?;
            }
            Ok(())
        })
    }

    pub fn set_member(&self, id: &str, member: &UpstreamGroupMember) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO upstream_group_members (upstream_id, group_id, own_sections_json) VALUES (?, ?, ?)
             ON CONFLICT (upstream_id) DO UPDATE SET
               group_id = excluded.group_id, own_sections_json = excluded.own_sections_json",
            params![member.upstream_id, id, serde_json::to_string(&member.own_sections)?],
        )?;
        Ok(())
    }

    pub fn remove_member(&self, upstream_id: &str) -> anyhow::Result<bool> {
        let removed = self.0.run(
            "DELETE FROM upstream_group_members WHERE upstream_id = ?",
            [upstream_id],
        )?;
        Ok(removed > 0)
    }

    /// Its upstreams stay as they are; the rules about it go. Keys that are
    /// limited to it are from then on to the upstreams it had.
    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        self.0.atomic(|| {
            self.0.api_keys().replace_upstream_group(id)?;
            self.0
                .run("DELETE FROM upstream_group_members WHERE group_id = ?", [id])?;
            self.0.access_records().delete_by_upstream_group(id)?;
            Ok(self.0.run("DELETE FROM upstream_groups WHERE id = ?", [id])? > 0)
        })
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0.run("DELETE FROM upstream_group_members", [])?;
            self.0.run("DELETE FROM upstream_groups", [])?;
            Ok(())
        })
    }
}
