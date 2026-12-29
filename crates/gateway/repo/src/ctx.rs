//! The repository handle and the per-call context its domains run in.
//!
//! The TypeScript `SqlRepo` (`gateway/repo/src/sql.ts`) is a set of async
//! domain objects over one synchronous `node:sqlite` connection. Here a call
//! takes the connection once on the blocking pool and runs synchronous domain
//! code against it, so a multi-statement method is never interleaved with
//! another request's statements.

use std::sync::Arc;

use anyhow::Context as _;
use floway_platform::FileStore;
use rusqlite::Connection;

use crate::SqlDatabase;
use crate::access_records::AccessRecords;
use crate::accounts::{
    AuthChallenges, OAuthIdentities, OAuthStates, Sessions, UserPasskeys, UserPreferencesRepo, UserRecoveryCodes,
    UserTotps,
};
use crate::agent_setup::AgentSetups;
use crate::api_keys::ApiKeys;
use crate::delegation::Delegation;
use crate::expiration_sweeps::ExpirationSweeps;
use crate::image_cache::ImageCache;
use crate::invitation_codes::InvitationCodes;
use crate::model_aliases::ModelAliases;
use crate::openai_responses::{
    HasherCache, OpenAIResponsesItemStore, OpenAIResponsesItems, OpenAIResponsesSnapshots, UpstreamResponsesState,
};
use crate::performance::Performance;
use crate::proxies::{Proxies, ProxyBackoffs};
use crate::queue::Queue;
use crate::request_logs::{RequestLogStatsCache, RequestLogs};
use crate::row::{Columns, Row};
use crate::scheduled_maintenance::ScheduledMaintenance;
use crate::settings::{ClientSettingsRepo, SiteSettingsCache, SiteSettingsRepo, WebSearchConfigRepo};
use crate::spilled_files::SpilledFiles;
use crate::upstream_groups::UpstreamGroupsRepo;
use crate::upstreams::{UpstreamMetrics, UpstreamModels, Upstreams};
use crate::usage::{Usage, WebSearchUsage};
use crate::users::{Groups, Users};
use floway_json::date::iso_string;

/// The clock and the random source the repository reads. Production uses
/// [`SystemRepoEnv`]; tests substitute deterministic ones.
pub trait RepoEnv: Send + Sync {
    /// `Date.now()`: milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
    /// `crypto.getRandomValues`.
    fn fill_random(&self, buf: &mut [u8]);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRepoEnv;

impl RepoEnv for SystemRepoEnv {
    fn now_ms(&self) -> i64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before 1970");
        i64::try_from(now.as_millis()).expect("clock in range")
    }

    fn fill_random(&self, buf: &mut [u8]) {
        rand::fill(buf);
    }
}

/// In-process state a `SqlRepo` instance keeps between calls.
#[derive(Debug, Default)]
pub struct RepoState {
    pub(crate) site_settings: SiteSettingsCache,
    pub(crate) request_log_stats: RequestLogStatsCache,
    pub(crate) responses_hashers: HasherCache,
}

/// `SqlRepo`: the database plus the environment its domains read.
#[derive(Clone)]
pub struct Repo {
    db: SqlDatabase,
    env: Arc<dyn RepoEnv>,
    files: FileStore,
    state: Arc<RepoState>,
    queue: Arc<Queue>,
}

impl Repo {
    pub fn new(db: SqlDatabase, files: FileStore, env: Arc<dyn RepoEnv>) -> Self {
        Self {
            db,
            env,
            files,
            state: Arc::default(),
            queue: Arc::default(),
        }
    }

    pub fn database(&self) -> &SqlDatabase {
        &self.db
    }

    /// Runs `f` on the blocking pool, for work that mixes statements with files
    /// or heavy computation and should not hold the connection throughout.
    pub async fn blocking<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Repo) -> anyhow::Result<T> + Send + 'static,
    {
        let repo = self.clone();
        tokio::task::spawn_blocking(move || f(&repo))
            .await
            .context("Repository task panicked or was cancelled")?
    }

    /// [`Repo::call`] on this thread, which must not be an async one.
    pub fn call_blocking<T>(&self, f: impl FnOnce(Ctx<'_>) -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.with_connection(f)
    }

    pub(crate) fn with_connection<T>(&self, f: impl FnOnce(Ctx<'_>) -> T) -> T {
        self.db
            .with_connection(|conn| f(Ctx::new(conn, self.env.as_ref(), self.state.as_ref())))
    }

    pub(crate) fn with_reader<T>(&self, conn: &Connection, f: impl FnOnce(Ctx<'_>) -> T) -> T {
        f(Ctx::new(conn, self.env.as_ref(), self.state.as_ref()))
    }

    pub(crate) fn queue(&self) -> &Queue {
        &self.queue
    }

    pub(crate) fn state(&self) -> &RepoState {
        &self.state
    }

    pub(crate) fn env(&self) -> &dyn RepoEnv {
        self.env.as_ref()
    }

    pub fn now_ms(&self) -> i64 {
        self.env.now_ms()
    }

    pub fn random_bytes<const N: usize>(&self) -> [u8; N] {
        let mut bytes = [0u8; N];
        self.env.fill_random(&mut bytes);
        bytes
    }

    pub fn files(&self) -> &FileStore {
        &self.files
    }

    pub fn openai_responses_items(&self) -> OpenAIResponsesItemStore<'_> {
        OpenAIResponsesItemStore(self)
    }
}

/// One call's view of the repository: the connection and the environment.
#[derive(Clone, Copy)]
pub struct Ctx<'c> {
    pub conn: &'c Connection,
    pub env: &'c dyn RepoEnv,
    pub state: &'c RepoState,
}

impl<'c> Ctx<'c> {
    pub fn new(conn: &'c Connection, env: &'c dyn RepoEnv, state: &'c RepoState) -> Self {
        Self { conn, env, state }
    }

    pub fn site_settings(self) -> SiteSettingsRepo<'c> {
        SiteSettingsRepo(self)
    }

    pub fn client_settings(self) -> ClientSettingsRepo<'c> {
        ClientSettingsRepo(self)
    }

    pub fn web_search_config(self) -> WebSearchConfigRepo<'c> {
        WebSearchConfigRepo(self)
    }

    /// `new Date().toISOString()`.
    pub fn now_iso(&self) -> String {
        iso_string(self.env.now_ms())
    }

    pub fn now_ms(&self) -> i64 {
        self.env.now_ms()
    }

    pub fn random_bytes<const N: usize>(&self) -> [u8; N] {
        let mut bytes = [0u8; N];
        self.env.fill_random(&mut bytes);
        bytes
    }

    pub fn access_records(self) -> AccessRecords<'c> {
        AccessRecords(self)
    }

    pub fn auth_challenges(self) -> AuthChallenges<'c> {
        AuthChallenges(self)
    }

    pub fn oauth_identities(self) -> OAuthIdentities<'c> {
        OAuthIdentities(self)
    }

    pub fn oauth_states(self) -> OAuthStates<'c> {
        OAuthStates(self)
    }

    pub fn sessions(self) -> Sessions<'c> {
        Sessions(self)
    }

    pub fn user_passkeys(self) -> UserPasskeys<'c> {
        UserPasskeys(self)
    }

    pub fn user_recovery_codes(self) -> UserRecoveryCodes<'c> {
        UserRecoveryCodes(self)
    }

    pub fn user_totp(self) -> UserTotps<'c> {
        UserTotps(self)
    }

    pub fn agent_setup(self) -> AgentSetups<'c> {
        AgentSetups(self)
    }

    pub fn user_preferences(self) -> UserPreferencesRepo<'c> {
        UserPreferencesRepo(self)
    }

    pub fn api_keys(self) -> ApiKeys<'c> {
        ApiKeys(self)
    }

    pub fn users(self) -> Users<'c> {
        Users(self)
    }

    pub fn groups(self) -> Groups<'c> {
        Groups(self)
    }

    pub fn invitation_codes(self) -> InvitationCodes<'c> {
        InvitationCodes(self)
    }

    pub fn proxies(self) -> Proxies<'c> {
        Proxies(self)
    }

    pub fn proxy_backoffs(self) -> ProxyBackoffs<'c> {
        ProxyBackoffs(self)
    }

    pub fn model_aliases(self) -> ModelAliases<'c> {
        ModelAliases(self)
    }

    pub fn upstreams(self) -> Upstreams<'c> {
        Upstreams(self)
    }

    pub fn delegation(self) -> Delegation<'c> {
        Delegation(self)
    }

    pub fn upstream_groups(self) -> UpstreamGroupsRepo<'c> {
        UpstreamGroupsRepo(self)
    }

    pub fn upstream_models(self) -> UpstreamModels<'c> {
        UpstreamModels(self)
    }

    pub fn upstream_metrics(self) -> UpstreamMetrics<'c> {
        UpstreamMetrics(self)
    }

    pub fn usage(self) -> Usage<'c> {
        Usage(self)
    }

    pub fn web_search_usage(self) -> WebSearchUsage<'c> {
        WebSearchUsage(self)
    }

    pub fn performance(self) -> Performance<'c> {
        Performance(self)
    }

    pub fn request_logs(self) -> RequestLogs<'c> {
        RequestLogs(self)
    }

    pub fn openai_responses_items(self) -> OpenAIResponsesItems<'c> {
        OpenAIResponsesItems(self)
    }

    pub fn openai_responses_snapshots(self) -> OpenAIResponsesSnapshots<'c> {
        OpenAIResponsesSnapshots(self)
    }

    pub fn upstream_responses_state(self) -> UpstreamResponsesState<'c> {
        UpstreamResponsesState(self)
    }

    pub fn image_cache(self) -> ImageCache<'c> {
        ImageCache(self)
    }

    pub fn spilled_files(self) -> SpilledFiles<'c> {
        SpilledFiles(self)
    }

    pub fn expiration_sweeps(self) -> ExpirationSweeps<'c> {
        ExpirationSweeps(self)
    }

    pub fn scheduled_maintenance(self) -> ScheduledMaintenance<'c> {
        ScheduledMaintenance(self)
    }

    /// `.all()`: every row through `map`.
    pub fn all<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        mut map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> anyhow::Result<Vec<T>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let columns = Columns::default();
        let rows = stmt.query_map(params, |row| map(&columns.row(row)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `.first()`: the first row through `map`, if any.
    pub fn first<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let columns = Columns::default();
        Ok(rows.next()?.map(|row| map(&columns.row(row))).transpose()?)
    }

    /// `.run()`: `meta.changes`.
    pub fn run(&self, sql: &str, params: impl rusqlite::Params) -> anyhow::Result<i64> {
        Ok(changes(self.conn.prepare_cached(sql)?.execute(params)?))
    }

    /// `runStatements` / `db.batch`: every statement `f` runs commits or
    /// rolls back together, also inside an open transaction.
    pub fn atomic<T>(&self, f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let (begin, commit, rollback) = if self.conn.is_autocommit() {
            ("BEGIN", "COMMIT", "ROLLBACK")
        } else {
            (
                "SAVEPOINT atomic",
                "RELEASE atomic",
                "ROLLBACK TO atomic; RELEASE atomic",
            )
        };
        self.conn.execute_batch(begin)?;
        let undo = Undo {
            conn: self.conn,
            rollback,
        };
        let value = f()?;
        self.conn.execute_batch(commit)?;
        std::mem::forget(undo);
        Ok(value)
    }
}

/// Rolls back unless forgotten, so also when the work panics.
struct Undo<'c> {
    conn: &'c Connection,
    rollback: &'static str,
}

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        // SQLite rolls back by itself on some error classes, and the explicit
        // ROLLBACK then fails with "no transaction is active"; the original
        // error is the one to report.
        // https://www.sqlite.org/lang_transaction.html
        let _ = self.conn.execute_batch(self.rollback);
    }
}

/// `result.meta.changes` as the JavaScript number the callers compare.
pub(crate) fn changes(n: usize) -> i64 {
    i64::try_from(n).expect("row count fits in i64")
}
