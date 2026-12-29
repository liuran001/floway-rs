//! The items and responses that clients refer to by ID. Port of
//! `openai-responses/lib/session/store.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, ensure};
use floway_gateway_repo::Repo;
use floway_gateway_repo::openai_responses::{
    StoredOpenAIResponsesItem, StoredOpenAIResponsesSnapshot, openai_responses_state_cutoff,
    quantize_openai_responses_refreshed_at,
};
use floway_json::{Json, JsonObject, ObjectExt, json};

use super::SessionError;
use crate::pipelines::chat::openai_responses::{input, kind, text};
use crate::pipelines::common::Services;
use crate::pipelines::common::stamp::hex_id;

/// `openaiResponsesItemId`.
fn id_of(item: &Json) -> Option<&str> {
    text(item, "id").filter(|id| !id.is_empty())
}

fn is(item: &Json, name: &str) -> bool {
    kind(item) == name
}

/// `assertSameItem`. The hash covers all that an item states.
fn assert_same(left: &StoredOpenAIResponsesItem, right: &StoredOpenAIResponsesItem) -> Result<()> {
    ensure!(
        left.id == right.id && left.api_key_id == right.api_key_id && left.item_hash == right.item_hash,
        "OpenAI Responses item id collision: {}",
        left.id
    );
    Ok(())
}

/// Fresher ones first: `compareOpenAIResponsesItemsByFreshness`. Items that
/// share a hash have IDs of the same make.
fn is_fresher(left: &StoredOpenAIResponsesItem, right: &StoredOpenAIResponsesItem) -> bool {
    (right.refreshed_at, &left.id) < (left.refreshed_at, &right.id)
}

/// What a client's WebSocket remembers, whatever is stored:
/// `MemoryOpenAIResponsesStatefulBacking`.
#[derive(Default)]
struct Memory {
    /// By API key and ID.
    items: BTreeMap<(String, String), StoredOpenAIResponsesItem>,
    snapshots: HashMap<(String, String), StoredOpenAIResponsesSnapshot>,
}

fn key_of(item: &StoredOpenAIResponsesItem) -> (String, String) {
    (item.api_key_id.clone(), item.id.clone())
}

impl Memory {
    fn lookup_items(&self, api_key_id: &str, ids: &[String], hashes: &[String]) -> Vec<StoredOpenAIResponsesItem> {
        // What a response goes on from is all asked for by ID.
        if hashes.is_empty() {
            let mut seen = HashSet::new();
            let ids = ids.iter().filter(|id| seen.insert(*id));
            let keys = ids.map(|id| (api_key_id.to_owned(), id.clone()));
            return keys.filter_map(|key| self.items.get(&key).cloned()).collect();
        }
        let ids: HashSet<&String> = ids.iter().collect();
        let hashes: HashSet<&String> = hashes.iter().collect();
        let is_asked_for =
            |item: &&StoredOpenAIResponsesItem| ids.contains(&item.id) || hashes.contains(&item.item_hash);
        let own = self.items.values().filter(|item| item.api_key_id == api_key_id);
        own.filter(is_asked_for).cloned().collect()
    }

    fn insert_items(&mut self, items: &[StoredOpenAIResponsesItem]) -> Result<()> {
        let mut inserted: BTreeMap<(String, String), StoredOpenAIResponsesItem> = BTreeMap::new();
        for item in items {
            let key = key_of(item);
            let refreshed_at = quantize_openai_responses_refreshed_at(item.refreshed_at)?;
            let mut known = inserted.get(&key).or_else(|| self.items.get(&key)).cloned();
            if let Some(known) = &known {
                assert_same(item, known)?;
            }
            let stored = known.get_or_insert_with(|| StoredOpenAIResponsesItem {
                refreshed_at,
                ..item.clone()
            });
            stored.refreshed_at = stored.refreshed_at.max(refreshed_at);
            inserted.insert(key, stored.clone());
        }
        self.items.extend(inserted);
        Ok(())
    }

    fn refresh_items(&mut self, items: &[StoredOpenAIResponsesItem], refreshed_at: i64) -> Result<()> {
        let refreshed_at = quantize_openai_responses_refreshed_at(refreshed_at)?;
        for item in items {
            ensure!(
                self.items.contains_key(&key_of(item)),
                "OpenAI Responses item disappeared before retention refresh: {}",
                item.id
            );
        }
        for item in items {
            if let Some(stored) = self.items.get_mut(&key_of(item)) {
                assert_same(item, stored)?;
                stored.refreshed_at = stored.refreshed_at.max(refreshed_at);
            }
        }
        Ok(())
    }

    /// A connection only remembers its latest response and the items of that.
    /// What only older ones refer to, such as all before a compaction, goes.
    /// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L125-L127>
    fn insert_snapshot(&mut self, snapshot: &StoredOpenAIResponsesSnapshot) -> Result<()> {
        let refreshed_at = quantize_openai_responses_refreshed_at(snapshot.refreshed_at)?;
        let key = (snapshot.api_key_id.clone(), snapshot.id.clone());
        if self
            .snapshots
            .get(&key)
            .is_some_and(|known| refreshed_at <= known.refreshed_at)
        {
            return Ok(());
        }
        self.snapshots.retain(|(api_key_id, _), _| *api_key_id != key.0);
        let snapshot = StoredOpenAIResponsesSnapshot {
            refreshed_at,
            ..snapshot.clone()
        };
        self.snapshots.insert(key, snapshot);
        self.prune();
        Ok(())
    }

    fn prune(&mut self) {
        let snapshots = self.snapshots.values();
        let referenced: HashSet<(&str, &str)> = snapshots
            .flat_map(|snapshot| {
                let ids = snapshot.item_ids.iter();
                ids.map(|id| (snapshot.api_key_id.as_str(), id.as_str()))
            })
            .collect();
        self.items
            .retain(|(api_key_id, id), _| referenced.contains(&(api_key_id.as_str(), id.as_str())));
    }
}

/// `OpenAIResponsesWebSocketSession`: what one connection remembers between
/// its turns.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L125>
#[derive(Clone, Default)]
pub struct ConnectionMemory(Arc<Mutex<Memory>>);

impl ConnectionMemory {
    fn with<T>(&self, work: impl FnOnce(&mut Memory) -> T) -> T {
        work(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L127>
    pub fn evict(&self, api_key_id: &str, response_id: &str) {
        self.with(|memory| {
            let key = (api_key_id.to_owned(), response_id.to_owned());
            memory.snapshots.remove(&key);
            memory.prune();
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BackingKind {
    Memory,
    Durable,
}

/// An item as a backing holds it.
struct Committed {
    item_hash: String,
    refreshed_at: i64,
}

impl Committed {
    fn of(item: &StoredOpenAIResponsesItem) -> Self {
        Self {
            item_hash: item.item_hash.clone(),
            refreshed_at: item.refreshed_at,
        }
    }
}

#[derive(Clone)]
enum Backing {
    Memory(ConnectionMemory),
    /// `RepoOpenAIResponsesStatefulBacking`.
    Durable {
        earliest_visible_cutoff: i64,
    },
}

impl Backing {
    /// A turn has at most one of each.
    fn kind(&self) -> BackingKind {
        match self {
            Self::Memory(_) => BackingKind::Memory,
            Self::Durable { .. } => BackingKind::Durable,
        }
    }

    fn lookup_items(
        &self,
        repo: &Repo,
        api_key_id: &str,
        ids: &[String],
        hashes: &[String],
    ) -> Result<Vec<StoredOpenAIResponsesItem>> {
        match self {
            Self::Memory(memory) => Ok(memory.with(|memory| memory.lookup_items(api_key_id, ids, hashes))),
            Self::Durable {
                earliest_visible_cutoff: cutoff,
            } => {
                let items = repo.openai_responses_items();
                let mut found = items.lookup_many(api_key_id, ids, *cutoff)?;
                found.extend(items.lookup_many_by_item_hash(api_key_id, hashes, *cutoff)?);
                Ok(found)
            }
        }
    }

    fn insert_items(&self, repo: &Repo, items: &[StoredOpenAIResponsesItem]) -> Result<()> {
        match self {
            Self::Memory(memory) => memory.with(|memory| memory.insert_items(items)),
            Self::Durable {
                earliest_visible_cutoff: cutoff,
            } => repo.openai_responses_items().insert_many(items, *cutoff),
        }
    }

    fn refresh_items(&self, repo: &Repo, items: &[StoredOpenAIResponsesItem], refreshed_at: i64) -> Result<()> {
        match self {
            Self::Memory(memory) => memory.with(|memory| memory.refresh_items(items, refreshed_at)),
            Self::Durable {
                earliest_visible_cutoff: cutoff,
            } => repo.openai_responses_items().refresh_many(items, refreshed_at, *cutoff),
        }
    }

    fn lookup_snapshot(
        &self,
        repo: &Repo,
        api_key_id: &str,
        id: &str,
    ) -> Result<Option<StoredOpenAIResponsesSnapshot>> {
        match self {
            Self::Memory(memory) => {
                let key = (api_key_id.to_owned(), id.to_owned());
                Ok(memory.with(|memory| memory.snapshots.get(&key).cloned()))
            }
            Self::Durable {
                earliest_visible_cutoff: cutoff,
            } => repo.call_blocking(|repo| repo.openai_responses_snapshots().lookup(api_key_id, id, *cutoff)),
        }
    }

    fn insert_snapshot(&self, repo: &Repo, snapshot: &StoredOpenAIResponsesSnapshot) -> Result<()> {
        match self {
            Self::Memory(memory) => memory.with(|memory| memory.insert_snapshot(snapshot)),
            Self::Durable { .. } => repo.call_blocking(|repo| repo.openai_responses_snapshots().insert(snapshot)),
        }
    }
}

/// `httpSessionWritesState`.
pub fn http_session_writes(retention_seconds: i64, store: Option<&Json>) -> bool {
    retention_seconds != 0 && store.and_then(Json::as_bool) != Some(false)
}

/// Whether the snapshot of a response goes on from the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotMode {
    Append,
    Replace,
}

/// `LayeredOpenAIResponsesStatefulStore`: the state one turn reads and writes.
/// Its methods read and write files and the database on the calling thread.
pub struct SessionStore {
    services: Services,
    reads: Vec<Backing>,
    writes: Vec<Backing>,
    loaded: HashMap<String, StoredOpenAIResponsesItem>,
    /// The freshest loaded item of a hash.
    by_hash: HashMap<String, String>,
    staged: Vec<String>,
    previous: Vec<String>,
    /// What each backing is known to hold, read or written in this turn, by ID.
    committed: HashMap<BackingKind, HashMap<String, Committed>>,
}

impl SessionStore {
    /// `createOpenAIResponsesHttpStore`, and with a connection's memory
    /// `createOpenAIResponsesWebSocketSession().createStore`.
    pub fn new(services: &Services, store: Option<&Json>, connection: Option<&ConnectionMemory>) -> Result<Self> {
        let retention = services.caller.client_settings.openai_responses_retention_seconds.value;
        let durable = if retention == 0 {
            None
        } else {
            Some(Backing::Durable {
                earliest_visible_cutoff: openai_responses_state_cutoff(services.started_at, retention)?,
            })
        };
        let memory = connection.cloned().map(Backing::Memory);
        let written = durable.clone().filter(|_| http_session_writes(retention, store));
        Ok(Self {
            services: services.clone(),
            reads: memory.clone().into_iter().chain(durable).collect(),
            writes: memory.into_iter().chain(written).collect(),
            loaded: HashMap::new(),
            by_hash: HashMap::new(),
            staged: Vec::new(),
            previous: Vec::new(),
            committed: HashMap::new(),
        })
    }

    pub fn writes_state(&self) -> bool {
        !self.writes.is_empty()
    }

    pub fn writes_durable_state(&self) -> bool {
        self.writes
            .iter()
            .any(|backing| matches!(backing, Backing::Durable { .. }))
    }

    /// Whether a turn that states these takes no state at all.
    pub fn is_idle(&self) -> bool {
        self.reads.is_empty() && self.writes.is_empty()
    }

    fn repo(&self) -> &Repo {
        self.services.repo()
    }

    fn api_key_id(&self) -> &str {
        &self.services.caller.api_key.id
    }

    fn now(&self) -> Result<i64> {
        quantize_openai_responses_refreshed_at(self.repo().now_ms())
    }

    /// Whether the item was news.
    fn remember(&mut self, item: StoredOpenAIResponsesItem) -> bool {
        let known = self.loaded.get(&item.id);
        if known.is_some_and(|known| known.refreshed_at >= item.refreshed_at) {
            return false;
        }
        let same = self.by_hash.get(&item.item_hash).and_then(|id| self.loaded.get(id));
        if same.is_none_or(|same| is_fresher(&item, same)) {
            self.by_hash.insert(item.item_hash.clone(), item.id.clone());
        }
        self.loaded.insert(item.id.clone(), item);
        true
    }

    fn load(&mut self, ids: Vec<String>, hashes: &[String]) -> Result<()> {
        let mut ids = ids;
        for backing in self.reads.clone() {
            ids.retain(|id| !self.loaded.contains_key(id));
            if ids.is_empty() && hashes.is_empty() {
                return Ok(());
            }
            for item in backing.lookup_items(self.repo(), self.api_key_id(), &ids, hashes)? {
                let (id, held) = (item.id.clone(), Committed::of(&item));
                if self.remember(item) {
                    let committed = self.committed.entry(backing.kind()).or_default();
                    committed.insert(id, held);
                }
            }
        }
        Ok(())
    }

    /// `loadSnapshot`: the items of the response a turn goes on from.
    fn load_snapshot(&mut self, id: &str) -> Result<Option<Vec<String>>> {
        for backing in self.reads.clone() {
            let Some(snapshot) = backing.lookup_snapshot(self.repo(), self.api_key_id(), id)? else {
                continue;
            };
            self.load(snapshot.item_ids.clone(), &[])?;
            if !snapshot.item_ids.iter().all(|id| self.loaded.contains_key(id)) {
                continue;
            }
            if self.writes_state() {
                let refreshed_at = self.now()?;
                let mut seen = HashSet::new();
                let unique = snapshot.item_ids.iter().filter(|id| seen.insert(*id));
                let unique: Vec<String> = unique.cloned().collect();
                self.commit_and_refresh(&unique, refreshed_at)?;
                let is_stale = snapshot.refreshed_at < refreshed_at;
                let refreshed = StoredOpenAIResponsesSnapshot {
                    refreshed_at,
                    ..snapshot.clone()
                };
                for write in &self.writes {
                    if write.kind() != backing.kind() || is_stale {
                        write.insert_snapshot(self.repo(), &refreshed)?;
                    }
                }
            }
            self.previous.clone_from(&snapshot.item_ids);
            return Ok(Some(snapshot.item_ids));
        }
        Ok(None)
    }

    /// Stores items a backing does not hold yet.
    fn insert_into(&mut self, at: usize, items: &[StoredOpenAIResponsesItem]) -> Result<()> {
        let backing = &self.writes[at];
        backing.insert_items(self.repo(), items)?;
        let committed = self.committed.entry(backing.kind()).or_default();
        for item in items {
            committed.insert(item.id.clone(), Committed::of(item));
        }
        Ok(())
    }

    /// `commitAndRefreshItems`, of distinct items that are loaded: each backing
    /// is only told of what it does not hold yet or holds as of an earlier day.
    fn commit_and_refresh(&mut self, ids: &[String], refreshed_at: i64) -> Result<()> {
        let mut plans = Vec::with_capacity(self.writes.len());
        for backing in &self.writes {
            let committed = self.committed.get(&backing.kind());
            let (mut missing, mut stale) = (Vec::new(), Vec::new());
            for item in ids.iter().filter_map(|id| self.loaded.get(id)) {
                let Some(known) = committed.and_then(|committed| committed.get(&item.id)) else {
                    missing.push(StoredOpenAIResponsesItem {
                        refreshed_at: item.refreshed_at.max(refreshed_at),
                        ..item.clone()
                    });
                    continue;
                };
                ensure!(
                    item.item_hash == known.item_hash,
                    "OpenAI Responses item id collision: {}",
                    item.id
                );
                if known.refreshed_at < refreshed_at {
                    stale.push(item.clone());
                }
            }
            plans.push((missing, stale));
        }
        for (at, (missing, _)) in plans.iter().enumerate() {
            if !missing.is_empty() {
                self.insert_into(at, missing)?;
            }
        }
        for (at, (_, stale)) in plans.iter().enumerate() {
            if stale.is_empty() {
                continue;
            }
            let backing = &self.writes[at];
            backing.refresh_items(self.repo(), stale, refreshed_at)?;
            let committed = self.committed.entry(backing.kind()).or_default();
            for item in stale {
                if let Some(known) = committed.get_mut(&item.id) {
                    known.refreshed_at = known.refreshed_at.max(refreshed_at);
                }
            }
        }
        for id in ids {
            if let Some(item) = self.loaded.get_mut(id) {
                item.refreshed_at = item.refreshed_at.max(refreshed_at);
            }
        }
        Ok(())
    }

    /// `expandPreviousResponseId`, `loadInputItems`, `hydrateOpenAIResponsesPayload`
    /// and `stageInputItems`: puts what the request refers to into it, and
    /// notes its own items for the next snapshot.
    pub fn resolve(&mut self, payload: &mut JsonObject) -> Result<Result<(), SessionError>> {
        let own = input(payload).to_vec();
        let mut items = Vec::new();
        if let Some(previous) = payload.get("previous_response_id").filter(|id| !id.is_null()) {
            let id = previous.as_str().unwrap_or_default().to_owned();
            let Some(ids) = self.load_snapshot(&id)? else {
                return Ok(Err(SessionError::PreviousResponseNotFound(id)));
            };
            payload.shift_remove("previous_response_id");
            items.extend(ids.into_iter().map(|id| json!({ "type": "item_reference", "id": id })));
        }
        let is_expanded = !items.is_empty();
        items.extend(own.iter().cloned());

        let mut seen = HashSet::new();
        let ids = items.iter().filter_map(id_of).filter(|id| seen.insert(*id));
        let ids: Vec<String> = ids.map(str::to_owned).collect();
        // Items without an ID are known by what they state.
        let mut hashes = vec![None; own.len()];
        if self.writes_state() {
            for (item, hash) in own.iter().zip(&mut hashes) {
                let is_loaded = is(item, "item_reference") || is(item, "compaction_trigger");
                if !is_loaded && id_of(item).is_none() {
                    *hash = Some(self.services.hasher().hash_value(item)?);
                }
            }
        }
        let known: Vec<String> = hashes.iter().flatten().cloned().collect();
        self.load(ids, &known)?;

        let mut is_changed = is_expanded;
        for item in &mut items {
            let Some(id) = id_of(item) else { continue };
            if let Some(stored) = self.loaded.get(id) {
                *item = stored.item.clone();
                is_changed = true;
            } else if is(item, "item_reference") {
                return Ok(Err(SessionError::ItemNotFound(id.to_owned())));
            }
        }
        if is_changed {
            payload.set("input", items);
        }
        if self.writes_state() {
            for (item, hash) in own.into_iter().zip(hashes) {
                self.stage(item, hash)?;
            }
        }
        Ok(Ok(()))
    }

    /// `stageInputItem`.
    fn stage(&mut self, item: Json, hash: Option<String>) -> Result<()> {
        if is(&item, "compaction_trigger") {
            return Ok(());
        }
        let stated = id_of(&item).map(str::to_owned);
        if let Some(id) = &stated
            && self.loaded.contains_key(id)
        {
            self.staged.push(id.clone());
            return Ok(());
        }
        let item_hash = match hash {
            Some(hash) => hash,
            None => self.services.hasher().hash_value(&item)?,
        };
        if stated.is_none()
            && let Some(known) = self.by_hash.get(&item_hash)
        {
            self.staged.push(known.clone());
            return Ok(());
        }
        let row = StoredOpenAIResponsesItem {
            id: stated.unwrap_or_else(|| hex_id("stored_")),
            api_key_id: self.api_key_id().to_owned(),
            item,
            item_hash,
            refreshed_at: self.now()?,
        };
        self.staged.push(row.id.clone());
        self.remember(row);
        Ok(())
    }

    /// `persistOutputItem`: stores an item an upstream finished.
    pub fn persist(&mut self, item: &Json) -> Result<String> {
        let id = id_of(item).with_context(|| format!("OpenAI Responses {} output has no id", kind(item)))?;
        let row = StoredOpenAIResponsesItem {
            id: id.to_owned(),
            api_key_id: self.api_key_id().to_owned(),
            item: item.clone(),
            item_hash: self.services.hasher().hash_value(item)?,
            refreshed_at: self.now()?,
        };
        let id = row.id.clone();
        if let Some(loaded) = self.loaded.get(&id) {
            assert_same(&row, loaded)?;
            self.commit_and_refresh(std::slice::from_ref(&id), row.refreshed_at)?;
            return Ok(id);
        }
        for at in 0..self.writes.len() {
            self.insert_into(at, std::slice::from_ref(&row))?;
        }
        self.remember(row);
        Ok(id)
    }

    /// `commitSnapshot`: makes a response one that later requests can go on
    /// from.
    pub fn commit_snapshot(&mut self, response_id: &str, mode: SnapshotMode, output: Vec<String>) -> Result<()> {
        if !self.writes_state() {
            return Ok(());
        }
        let item_ids = match mode {
            SnapshotMode::Replace => output,
            SnapshotMode::Append => [self.previous.clone(), self.staged.clone(), output].concat(),
        };
        if item_ids.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let unique: Vec<String> = item_ids.iter().filter(|id| seen.insert(*id)).cloned().collect();
        for id in &unique {
            ensure!(
                self.loaded.contains_key(id),
                "OpenAI Responses snapshot item disappeared before commit: {id}"
            );
        }
        let refreshed_at = self.now()?;
        self.commit_and_refresh(&unique, refreshed_at)?;
        let oldest = unique
            .iter()
            .filter_map(|id| Some(self.loaded.get(id)?.refreshed_at))
            .min();
        let snapshot = StoredOpenAIResponsesSnapshot {
            id: response_id.to_owned(),
            api_key_id: self.api_key_id().to_owned(),
            item_ids,
            refreshed_at: oldest.unwrap_or(refreshed_at),
        };
        for backing in &self.writes {
            backing.insert_snapshot(self.repo(), &snapshot)?;
        }
        Ok(())
    }
}
