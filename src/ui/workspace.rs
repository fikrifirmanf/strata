//! A workspace is one open connection: sidebar, tabs, toolbar, console, right panel and modals.

use super::assistant::Assistant;
use super::diagram::DiagramTab;
use super::dialogs::{self, Modal, ModalOutcome};
use super::editor::Catalog;
use super::grid::{self, GridState, ResultSource};
use super::metrics::MetricsTab;
use super::query_tab::{self, QueryTab};
use super::table_tab::{TableTab, TableView};
use super::*;
use crate::db::*;
use crate::model::*;
use crate::runtime::{take, Session, Task};
use crate::store::Store;
use egui::{vec2, RichText};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

pub enum WorkspaceCommand {
    Close(uuid::Uuid),
    Reconnect(uuid::Uuid),
    Quit,
}

#[derive(Clone, PartialEq)]
enum TransactionAction {
    CloseTab(u64), CloseOthers(u64), CloseWorkspace, Quit, Reconnect,
    Database(String), Schema(String), AutoCommit(u64, bool), Abandon(u64),
}

pub struct WorkspaceChoice {
    pub id: uuid::Uuid,
    pub name: String,
}

/// App-wide state a workspace may read or change.
pub struct Shared<'a> {
    pub store: &'a Store,
    pub settings: &'a Settings,
    pub queries: &'a mut Vec<SavedQuery>,
    pub boards: &'a mut Vec<MetricsBoard>,
    pub toasts: &'a mut Toasts,
    pub edit_connection: &'a mut Option<uuid::Uuid>,
    pub workspace_choices: &'a [WorkspaceChoice],
    pub switch_workspace: &'a mut Option<uuid::Uuid>,
    pub show_home: &'a mut bool,
    pub open_settings: &'a mut bool,
    pub workspace_command: &'a mut Option<WorkspaceCommand>,
    pub create_connection: &'a mut Option<ConnectionConfig>,
    pub app_request: &'a mut Option<AppRequest>,
}

/// Requests the workspace hands up to the app shell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppRequest {
    About,
    ToggleTheme,
    CheckForUpdates,
    NewWindow,
}

pub struct TabCtx<'a> {
    pub ctx: &'a egui::Context,
    pub session: &'a Arc<Session>,
    pub settings: &'a Settings,
    pub store: &'a Store,
    pub actions: &'a mut Vec<WsAction>,
}

/// Work that may need safe-mode approval before it reaches the server.
#[derive(Debug, Clone, PartialEq)]
pub enum Gated {
    Query { tab: u64, sql: String },
    Changes(u64),
    Script { stmts: Vec<String>, label: String, refresh: bool },
}

pub enum WsAction {
    Toast(ToastKind, String),
    OpenDefinitionSql(DbObject),
    OpenObject { obj: DbObject, structure: bool, new_tab: bool },
    OpenTableFiltered { table: TableRef, column: String, value: Option<String> },
    OpenQuery { sql: String, title: Option<String>, run: bool },
    OpenSqlFile,
    OpenSqlFilePath(std::path::PathBuf),
    OpenSqlInEditor { path: Option<std::path::PathBuf>, sql: String },
    RunQuery { tab_id: u64, sql: String },
    SetAutoCommit { tab: u64, enabled: bool },
    ResolveUncertain(u64),
    RunScript { stmts: Vec<String>, label: String, refresh: bool },
    Gate(Gated),
    RequestCommit(u64),
    PreviewCommit(u64),
    SaveQuery(u64),
    SaveQueryAsFile(u64),
    ReloadSqlFile(u64),
    ExportTable(TableRef, BrowseRequest),
    ExportResult { columns: Vec<String>, rows: Vec<Vec<Cell>> },
    QuickLookText { title: String, text: String },
    RecordHistory { sql: String, elapsed_ms: u64, ok: bool },
    RefreshObjects,
    LoadCompletionCatalog(String),
    SwitchDatabase(String),
    SwitchSchema(String),
    ToggleRowDetail,
    ShowModal(Box<Modal>),
    OpenAdmin(AdminKind),
    OpenMetrics(Option<uuid::Uuid>),
    OpenDiagram,
    KillProcess(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminKind {
    Processes,
    Users,
}

pub struct AdminTab {
    pub id: u64,
    pub kind: AdminKind,
    data: QueryResult,
    rows: Vec<Vec<Cell>>,
    task: Option<Task<anyhow::Result<QueryResult>>>,
    grid: GridState,
    error: Option<String>,
    auto_refresh: bool,
    last: Instant,
}

pub enum TabKind {
    Table(Box<TableTab>),
    Query(Box<QueryTab>),
    Admin(Box<AdminTab>),
    Metrics(Box<MetricsTab>),
    Diagram(Box<DiagramTab>),
}

pub struct Tab {
    pub id: u64,
    pub kind: TabKind,
}

impl Tab {
    fn title(&self) -> String {
        match &self.kind {
            TabKind::Table(t) => t.title(),
            TabKind::Query(q) => q.title.clone(),
            TabKind::Admin(a) => if a.kind == AdminKind::Processes { "Processes".into() } else { "Users".into() },
            TabKind::Metrics(m) => m.title(),
            TabKind::Diagram(d) => d.title(),
        }
    }

    fn icon(&self) -> Icon {
        match &self.kind {
            TabKind::Table(t) => match t.obj.kind {
                ObjectKind::View | ObjectKind::MaterializedView => Icon::View,
                ObjectKind::Function | ObjectKind::Procedure => Icon::Function,
                ObjectKind::Keys => Icon::Key,
                _ => Icon::Table,
            },
            TabKind::Query(_) => Icon::Code,
            TabKind::Admin(a) => if a.kind == AdminKind::Processes { Icon::Activity } else { Icon::Users },
            TabKind::Metrics(_) => Icon::Chart,
            TabKind::Diagram(_) => Icon::Graph,
        }
    }

    fn dirty(&self) -> bool {
        match &self.kind {
            TabKind::Table(t) => t.has_changes(),
            TabKind::Query(q) => q.has_pending_transaction() || (q.dirty && (q.saved_id.is_some() || q.file_path.is_some())),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarMode {
    Items,
    Queries,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightPanel {
    None,
    RowDetail,
    Assistant,
}

struct InitData {
    databases: Vec<String>,
    current_db: String,
    schemas: Vec<String>,
    schema: String,
    objects: Vec<DbObject>,
}

pub struct Workspace {
    pub cfg: ConnectionConfig,
    pub session: Option<Arc<Session>>,
    connecting: Option<Task<anyhow::Result<Session>>>,
    pub connect_error: Option<String>,
    init_task: Option<Task<anyhow::Result<InitData>>>,
    context_ready: bool,
    objects_task: Option<Task<anyhow::Result<Vec<DbObject>>>>,
    definition_task: Option<Task<anyhow::Result<(DbObject, String)>>>,
    columns_task: Option<Task<anyhow::Result<Vec<(String, String)>>>>,
    completion_task: Option<(String, Task<anyhow::Result<QueryResult>>)>,
    script_task: Option<(String, bool, Task<anyhow::Result<()>>)>,
    kill_task: Option<Task<anyhow::Result<()>>>,
    ping_task: Option<Task<anyhow::Result<u64>>>,
    /// Round trip of the last keep-alive ping.
    pub latency_ms: Option<u64>,
    stats_task: Option<Task<anyhow::Result<Vec<TableStat>>>>,
    pub stats: std::collections::HashMap<String, TableStat>,
    pub databases: Vec<String>,
    pub current_db: String,
    pub schemas: Vec<String>,
    pub schema: String,
    pub objects: Vec<DbObject>,
    pub catalog: Catalog,
    database_picker: super::location_picker::LocationPicker,
    schema_picker: super::location_picker::LocationPicker,
    transaction_action: Option<TransactionAction>,
    resolving_transactions: bool,
    sidebar_search: String,
    sidebar_mode: SidebarMode,
    collapsed: HashSet<ObjectKind>,
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_id: u64,
    pub right: RightPanel,
    pub console: bool,
    assistant: Assistant,
    history: Vec<HistoryEntry>,
    history_loaded: bool,
    history_search: String,
    queries_search: String,
    pub modal: Option<Modal>,
    last_ping: Instant,
    pub status: ConnState,
    /// SQL to open and run once the connection is ready (`--run`).
    pub run_after_connect: Option<String>,
    /// SQL to open (not run) once the connection is ready.
    pending_query: Option<String>,
    /// Development hook: UI steps from STRATA_SCRIPT, replayed once connected (see `script_step`).
    script: std::collections::VecDeque<String>,
    script_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    Failed,
    Lost,
}

impl Workspace {
    pub fn open(cfg: ConnectionConfig, ctx: &egui::Context) -> Self {
        let mut ws = Workspace {
            cfg: cfg.clone(),
            session: None,
            connecting: None,
            connect_error: None,
            init_task: None,
            context_ready: false,
            objects_task: None,
            definition_task: None,
            columns_task: None,
            completion_task: None,
            script_task: None,
            kill_task: None,
            ping_task: None,
            latency_ms: None,
            stats_task: None,
            stats: Default::default(),
            databases: vec![],
            current_db: String::new(),
            schemas: vec![],
            schema: String::new(),
            objects: vec![],
            catalog: Catalog::default(),
            database_picker: Default::default(),
            schema_picker: Default::default(),
            transaction_action: None,
            resolving_transactions: false,
            sidebar_search: String::new(),
            sidebar_mode: SidebarMode::Items,
            collapsed: HashSet::new(),
            tabs: vec![],
            active: 0,
            next_id: 1,
            right: RightPanel::None,
            console: false,
            assistant: Assistant::default(),
            history: vec![],
            history_loaded: false,
            history_search: String::new(),
            queries_search: String::new(),
            modal: None,
            last_ping: Instant::now(),
            status: ConnState::Connecting,
            run_after_connect: None,
            pending_query: None,
            script: take_script(),
            script_at: Instant::now(),
        };
        ws.connect(ctx);
        ws
    }

    /// Opens `sql` in a query tab now, or once the connection is ready.
    pub fn id(&self) -> uuid::Uuid {
        self.cfg.id
    }

    pub fn connect(&mut self, ctx: &egui::Context) {
        let cfg = self.cfg.clone();
        self.status = ConnState::Connecting;
        self.connect_error = None;
        self.context_ready = false;
        self.completion_task = None;
        self.catalog = Catalog::default();
        self.connecting = Some(Task::spawn(ctx, async move { Session::open(cfg).await }));
    }

    pub fn reconnect(&mut self, ctx: &egui::Context) {
        if self.defer_transaction_action(TransactionAction::Reconnect) { return; }
        self.reset_query_connections();
        if let Some(s) = self.session.take() {
            let d = s.driver.clone();
            crate::runtime::rt().spawn(async move { d.lock().await.close().await });
        }
        self.connect(ctx);
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn load_init(&mut self, ctx: &egui::Context, switch_to: Option<String>) {
        let Some(s) = &self.session else { return };
        self.context_ready = false;
        self.completion_task = None;
        self.catalog = Catalog::default();
        let wanted_schema = self.schema.clone();
        self.init_task = Some(s.spawn(ctx, move |d| async move {
            let mut d = d.lock().await;
            if let Some(db) = switch_to {
                d.switch_database(&db).await?;
            }
            let databases = d.databases().await.unwrap_or_default();
            let current_db = d.current_database();
            let schemas = d.schemas().await.unwrap_or_default();
            let default = d.default_schema();
            let schema = [wanted_schema, default]
                .into_iter()
                .find(|s| !s.is_empty() && (schemas.is_empty() || schemas.contains(s)))
                .or_else(|| schemas.first().cloned())
                .unwrap_or_default();
            let objects = d.objects(&schema).await?;
            Ok(InitData { databases, current_db, schemas, schema, objects })
        }));
    }

    fn load_objects(&mut self, ctx: &egui::Context) {
        let Some(s) = &self.session else { return };
        let schema = self.schema.clone();
        self.objects_task = Some(s.spawn(ctx, move |d| async move { d.lock().await.objects(&schema).await }));
    }

    fn load_catalog_columns(&mut self, ctx: &egui::Context) {
        let Some(s) = &self.session else { return };
        let schema = self.schema.clone();
        self.columns_task = Some(s.spawn(ctx, move |d| async move { d.lock().await.all_columns(&schema).await }));
    }

    fn set_objects(&mut self, objects: Vec<DbObject>, ctx: &egui::Context) {
        if self.cfg.driver.dialect() == Dialect::SqlServer {
            self.catalog.databases = self.databases.clone();
            if !self.current_db.is_empty() && !self.catalog.databases.iter().any(|name| name.eq_ignore_ascii_case(&self.current_db)) {
                self.catalog.databases.push(self.current_db.clone());
            }
            self.catalog.current_database = self.current_db.clone();
            self.catalog.schemas = self.schemas.clone();
            self.catalog.schema = self.schema.clone();
            self.catalog.namespaces.clear();
            self.catalog.failed_databases.clear();
            self.completion_task = None;
        }
        self.catalog.tables = objects.iter().filter(|o| o.kind.has_rows()).map(|o| o.name.clone()).collect();
        self.catalog.columns.clear();
        self.objects = objects;
        self.load_catalog_columns(ctx);
        if let Some(s) = &self.session {
            let schema = self.schema.clone();
            self.stats_task = Some(s.spawn(ctx, move |d| async move { d.lock().await.table_stats(&schema).await }));
        }
    }

    fn poll(&mut self, ctx: &egui::Context, sh: &mut Shared) {
        if let Some(r) = take(&mut self.connecting) {
            match r {
                Ok(s) => {
                    self.session = Some(Arc::new(s));
                    self.status = ConnState::Connected;
                    self.last_ping = Instant::now();
                    self.load_init(ctx, None);
                }
                Err(e) => {
                    self.status = ConnState::Failed;
                    self.connect_error = Some(format!("{e:#}"));
                }
            }
        }
        if let Some(r) = take(&mut self.init_task) {
            match r {
                Ok(d) => {
                    self.reset_query_connections();
                    self.databases = d.databases;
                    self.current_db = d.current_db;
                    self.schemas = d.schemas;
                    self.schema = d.schema;
                    self.context_ready = true;
                    self.set_objects(d.objects, ctx);
                    if let Some(sql) = self.run_after_connect.take() {
                        self.handle(WsAction::OpenQuery { sql, title: None, run: true }, sh, ctx);
                    } else if let Some(sql) = self.pending_query.take() {
                        self.handle(WsAction::OpenQuery { sql, title: None, run: false }, sh, ctx);
                    } else if self.tabs.is_empty() {
                        if let Some(first) = self.objects.iter().find(|o| o.kind.has_rows()).cloned() {
                            self.open_object(first, false, false, sh.settings);
                        }
                    }
                }
                Err(e) => sh.toasts.error(format!("{e:#}")),
            }
        }
        if let Some(result) = take(&mut self.definition_task) {
            match result {
                Ok((object, sql)) => self.handle(WsAction::OpenQuery { sql, title: Some(format!("Definition · {}", object.display_name())), run: false }, sh, ctx),
                Err(error) => sh.toasts.error(format!("Cannot read definition: {error:#}")),
            }
        }
        if let Some(r) = take(&mut self.objects_task) {
            match r {
                Ok(o) => self.set_objects(o, ctx),
                Err(e) => sh.toasts.error(format!("{e:#}")),
            }
        }
        if let Some(r) = take(&mut self.stats_task) {
            self.stats = r.unwrap_or_default().into_iter().map(|t| (t.name.clone(), t)).collect();
        }
        if let Some(Ok(pairs)) = take(&mut self.columns_task) {
            self.catalog.columns.clear();
            for (t, c) in pairs {
                self.catalog.columns.entry(t).or_default().push(c);
            }
        }
        if let Some((_, task)) = &mut self.completion_task {
            if let Some(result) = task.poll() {
                let (database, _) = self.completion_task.take().expect("completion task present");
                match result {
                    Ok(rows) => self.catalog.cache_database(&database, &rows),
                    Err(error) => {
                        self.catalog.failed_databases.insert(database.to_lowercase());
                        sh.toasts.error(format!("Cannot load suggestions for {database}: {error:#}"));
                    }
                }
            }
        }
        if let Some((_, _, task)) = &mut self.script_task {
            if let Some(r) = task.poll() {
                let (label, refresh, _) = self.script_task.take().expect("script task present");
                match r {
                    Ok(()) => {
                        sh.toasts.success(label);
                        if refresh {
                            self.load_init(ctx, None);
                        }
                        self.reload_active_tables(ctx, sh.settings, sh.store);
                    }
                    Err(e) => sh.toasts.error(format!("{e:#}")),
                }
            }
        }
        if let Some(r) = take(&mut self.kill_task) {
            match r {
                Ok(()) => sh.toasts.success("Process killed"),
                Err(e) => sh.toasts.error(format!("{e:#}")),
            }
        }
        if let Some(r) = take(&mut self.ping_task) {
            match r {
                Ok(ms) => {
                    self.latency_ms = Some(ms);
                    if self.status == ConnState::Lost {
                        self.status = ConnState::Connected;
                    }
                }
                Err(_) => self.status = ConnState::Lost,
            }
        }
        // Ping every 30 s to keep connections open; the first ping measures latency.
        let due = self.last_ping.elapsed().as_secs() >= 30 || (self.latency_ms.is_none() && self.status == ConnState::Connected);
        if (self.cfg.keep_alive || self.latency_ms.is_none()) && self.status != ConnState::Connecting && due && self.ping_task.is_none() {
            if let Some(s) = &self.session {
                // Skip the ping while a query holds the connection.
                if s.driver.try_lock().is_ok() {
                    self.ping_task = Some(s.spawn(ctx, |d| async move {
                        let t = Instant::now();
                        d.lock().await.ping().await?;
                        Ok(t.elapsed().as_millis() as u64)
                    }));
                }
            }
            self.last_ping = Instant::now();
        }
        ctx.request_repaint_after(std::time::Duration::from_secs(30));
    }

    fn reload_active_tables(&mut self, ctx: &egui::Context, settings: &Settings, store: &Store) {
        let Some(session) = self.session.clone() else { return };
        let mut actions = Vec::new();
        if let Some(Tab { kind: TabKind::Table(t), .. }) = self.tabs.get_mut(self.active) {
            let cx = TabCtx { ctx, session: &session, settings, store, actions: &mut actions };
            t.load_meta(&cx);
            t.reload(&cx);
        }
    }

    pub fn open_object(&mut self, obj: DbObject, structure: bool, new_tab: bool, settings: &Settings) {
        let structure = structure || !obj.kind.has_rows();
        if let Some(i) = self.tabs.iter().position(|t| matches!(&t.kind, TabKind::Table(tt) if tt.obj == obj)) {
            self.active = i;
            if let TabKind::Table(t) = &mut self.tabs[i].kind {
                if structure {
                    t.view = TableView::Structure;
                }
            }
            return;
        }
        let id = self.new_id();
        let mut tab = TableTab::new(id, obj, if structure { TableView::Structure } else { TableView::Data }, settings.page_size);
        tab.preview = !new_tab;
        let tab = Tab { id, kind: TabKind::Table(Box::new(tab)) };
        // Single-click opens a preview tab, replaced until it is touched.
        let replace = if new_tab { None } else { self.tabs.iter().position(|t| matches!(&t.kind, TabKind::Table(tt) if tt.preview && !tt.has_changes())) };
        match replace {
            Some(i) => {
                self.tabs[i] = tab;
                self.active = i;
            }
            None => {
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
            }
        }
    }

    pub fn open_query(&mut self, sql: String, title: Option<String>) -> u64 {
        let id = self.new_id();
        let n = self.tabs.iter().filter(|t| matches!(t.kind, TabKind::Query(_))).count() + 1;
        let title = title.unwrap_or_else(|| format!("Query {n}"));
        self.tabs.push(Tab { id, kind: TabKind::Query(Box::new(QueryTab::new(id, title, sql))) });
        self.active = self.tabs.len() - 1;
        id
    }

    pub fn open_sql_in_editor(&mut self, path: Option<std::path::PathBuf>, sql: String) -> u64 {
        if let Some(ref p) = path {
            let target = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            if let Some(i) = self.tabs.iter().position(|t| match &t.kind {
                TabKind::Query(q) => q.file_path.as_ref().is_some_and(|existing| {
                    std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf()) == target
                }),
                _ => false,
            }) {
                self.active = i;
                return self.tabs[i].id;
            }
        }
        if let Some(Tab { id, kind: TabKind::Query(q) }) = self.tabs.get_mut(self.active) {
            if q.is_blank_scratch() {
                if let Some(p) = path {
                    q.attach_file(p, sql);
                } else {
                    q.sql = sql;
                    q.editor.reset_cursor();
                    q.dirty = false;
                }
                return *id;
            }
        }
        let id = self.new_id();
        let tab = match path {
            Some(p) => QueryTab::from_file(id, p, sql),
            None => {
                let n = self.tabs.iter().filter(|t| matches!(t.kind, TabKind::Query(_))).count() + 1;
                QueryTab::new(id, format!("Query {n}"), sql)
            }
        };
        self.tabs.push(Tab { id, kind: TabKind::Query(Box::new(tab)) });
        self.active = self.tabs.len() - 1;
        id
    }

    #[cfg(target_os = "macos")]
    pub fn handle_native_menu(&mut self, action: &str, sh: &mut Shared, ctx: &egui::Context) {
        match action {
            "explorer" => self.sidebar_mode = SidebarMode::Items,
            "saved_queries" => self.sidebar_mode = SidebarMode::Queries,
            "history" => self.sidebar_mode = SidebarMode::History,
            "new_query" => { self.open_query(String::new(), None); }
            "open_sql_file" => self.handle(WsAction::OpenSqlFile, sh, ctx),
            "save_sql_file_as" => {
                if let Some(tab) = self.tabs.get(self.active).filter(|t| matches!(t.kind, TabKind::Query(_))) {
                    self.handle(WsAction::SaveQueryAsFile(tab.id), sh, ctx);
                }
            }
            "close_connection" => *sh.workspace_command = Some(WorkspaceCommand::Close(self.cfg.id)),
            "reconnect" => self.reconnect(ctx),
            "console" => self.console = !self.console,
            "inspector" => self.right = if self.right == RightPanel::RowDetail { RightPanel::None } else { RightPanel::RowDetail },
            "new_database" => self.handle(WsAction::ShowModal(Box::new(Modal::NewDatabase { name: String::new(), encoding: String::new() })), sh, ctx),
            "new_table" => self.handle(WsAction::ShowModal(Box::new(Modal::create_table(self.schema.clone(), self.cfg.driver.dialect()))), sh, ctx),
            "refresh_objects" => self.load_objects(ctx),
            "graph" => self.handle(WsAction::OpenDiagram, sh, ctx),
            "run_query" => {
                let query = self.tabs.get(self.active).and_then(|tab| match &tab.kind { TabKind::Query(query) => Some((tab.id, query.sql.clone())), _ => None });
                if let Some((tab_id, sql)) = query {
                    self.handle(WsAction::RunQuery { tab_id, sql }, sh, ctx);
                }
            }
            "connection_info" => {
                let version = self.session.as_ref().and_then(|session| session.server_version.clone()).unwrap_or_else(|| "Version unavailable".into());
                self.handle(WsAction::QuickLookText { title: "Connection information".into(), text: format!("{}\n{}\nDatabase: {}\nSchema: {}\nServer: {}", self.cfg.display_name(), self.cfg.driver.label(), self.current_db, self.schema, version) }, sh, ctx);
            }
            "shortcuts" => self.handle(WsAction::QuickLookText { title: "Keyboard shortcuts".into(), text: "⌘T  New query\n⌘O  Open SQL file\n⌘P  Find tables and commands\n⌘K  Switch database\n⌘Enter  Run statement\n⌘Shift+Enter  Run all\n⌘S  Review changes or save query/file\n⌘Shift+S  Save SQL file as\n⌘R  Reload table\nSpace  Quick Look".into() }, sh, ctx),
            _ => {}
        }
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn close_tab(&mut self, i: usize) {
        if let Some(tab) = self.tabs.get(i) {
            if self.defer_transaction_action(TransactionAction::CloseTab(tab.id)) { return; }
        }
        if i < self.tabs.len() {
            self.tabs.remove(i);
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len().saturating_sub(1);
            } else if self.active > i {
                self.active -= 1;
            }
        }
    }

    fn relevant_query(action: &TransactionAction, id: u64) -> bool {
        match action { TransactionAction::CloseTab(tab) | TransactionAction::AutoCommit(tab, _) | TransactionAction::Abandon(tab) => id == *tab, TransactionAction::CloseOthers(keep) => id != *keep, _ => true }
    }

    pub fn has_pending_transactions(&self) -> bool {
        self.tabs.iter().any(|tab| matches!(&tab.kind, TabKind::Query(q) if q.has_pending_transaction() || q.transaction_busy()))
    }

    pub fn request_close(&mut self, quit: bool) {
        if self.transaction_action.is_none() {
            self.transaction_action = Some(if quit { TransactionAction::Quit } else { TransactionAction::CloseWorkspace });
            self.resolving_transactions = false;
        }
    }

    fn cancel_active_query(&self) {
        if let Some(session) = &self.session {
            if let Some(Tab { kind: TabKind::Query(q), .. }) = self.tabs.get(self.active) { q.cancel(session); }
            else { session.cancel(); }
        }
    }

    fn defer_transaction_action(&mut self, action: TransactionAction) -> bool {
        if self.tabs.iter().any(|tab| Self::relevant_query(&action, tab.id) && matches!(&tab.kind, TabKind::Query(q) if q.has_pending_transaction() || q.transaction_busy())) {
            // Keep the first requested action while a resolution is in progress.
            if self.transaction_action.is_none() { self.transaction_action = Some(action); }
            true
        } else { false }
    }

    fn reset_query_connections(&mut self) {
        for tab in &mut self.tabs { if let TabKind::Query(q) = &mut tab.kind { q.reset_connection(); } }
    }

    pub fn poll_transactions(&mut self) {
        for tab in &mut self.tabs { if let TabKind::Query(q) = &mut tab.kind { q.poll_transaction(); } }
    }

    fn apply_transaction_action(&mut self, action: TransactionAction, ctx: &egui::Context, sh: &mut Shared) {
        match action {
            TransactionAction::CloseTab(id) => if let Some(i) = self.tab_index(id) { self.close_tab(i); },
            TransactionAction::CloseOthers(keep) => { self.tabs.retain(|tab| tab.id == keep); self.active = 0; }
            TransactionAction::CloseWorkspace => *sh.workspace_command = Some(WorkspaceCommand::Close(self.id())),
            TransactionAction::Quit => *sh.workspace_command = Some(WorkspaceCommand::Quit),
            TransactionAction::Reconnect => self.reconnect(ctx),
            TransactionAction::Database(db) => self.handle(WsAction::SwitchDatabase(db), sh, ctx),
            TransactionAction::Schema(schema) => self.handle(WsAction::SwitchSchema(schema), sh, ctx),
            TransactionAction::AutoCommit(id, enabled) => if let Some(i) = self.tab_index(id) { if let TabKind::Query(q) = &mut self.tabs[i].kind { q.auto_commit = enabled; q.reset_connection(); } },
            TransactionAction::Abandon(_) => {}
        }
    }

    fn transaction_dialog(&mut self, ctx: &egui::Context, sh: &mut Shared) {
        let Some(action) = self.transaction_action.clone() else { return };
        let relevant: Vec<usize> = self.tabs.iter().enumerate().filter(|(_, tab)| Self::relevant_query(&action, tab.id)).filter_map(|(i, tab)| matches!(tab.kind, TabKind::Query(_)).then_some(i)).collect();
        let busy = relevant.iter().any(|&i| matches!(&self.tabs[i].kind, TabKind::Query(q) if q.transaction_busy()));
        let pending = relevant.iter().any(|&i| matches!(&self.tabs[i].kind, TabKind::Query(q) if q.has_pending_transaction()));
        let failed = relevant.iter().any(|&i| matches!(&self.tabs[i].kind, TabKind::Query(q) if q.transaction_error.is_some()));
        if !busy && !pending && (!self.resolving_transactions || !failed) {
            self.transaction_action = None; self.resolving_transactions = false;
            self.apply_transaction_action(action, ctx, sh); return;
        }
        if self.resolving_transactions && !busy { self.resolving_transactions = false; }
        let mut choice = None;
        let abandon = matches!(action, TransactionAction::Abandon(_));
        let can_commit = relevant.iter().all(|&i| match &self.tabs[i].kind { TabKind::Query(q) => !q.has_pending_transaction() || q.transaction_state() == crate::query_transaction::TransactionState::Active, _ => true });
        let response = egui::Modal::new(egui::Id::unique(("pending-query-transaction", self.id()))).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(if abandon { "Close uncertain connection?" } else { "Resolve pending transactions" });
            ui.label(if abandon { "The server outcome is unknown. Closing this connection cannot confirm whether earlier changes committed. Check the database before retrying." } else { "Choose Commit or Rollback before continuing. Cancel keeps your query tabs and pending work open." });
            for &i in &relevant {
                if let TabKind::Query(q) = &self.tabs[i].kind {
                    if q.has_pending_transaction() || q.transaction_busy() { ui.label(format!("• {}", q.title)); }
                    if let Some(error) = &q.transaction_error { ui.colored_label(p().danger, error); }
                }
            }
            if busy { ui.horizontal(|ui| { ui.spinner(); ui.label("Waiting for the running operation…"); }); }
            ui.horizontal(|ui| {
                if abandon {
                    if ui.add_enabled(!busy, egui::Button::new("Close connection")).clicked() { choice = Some(2); }
                } else {
                    if ui.add_enabled(!busy && can_commit && pending, egui::Button::new("Commit")).clicked() { choice = Some(1); }
                    if ui.add_enabled(!busy && pending, egui::Button::new("Rollback")).clicked() { choice = Some(0); }
                    let uncertain = relevant.iter().any(|&i| matches!(&self.tabs[i].kind, TabKind::Query(q) if q.transaction_state() == crate::query_transaction::TransactionState::Unknown));
                    if uncertain && ui.add_enabled(!busy, egui::Button::new("Close uncertain connections")).clicked() { choice = Some(2); }
                }
                if ui.add_enabled(!self.resolving_transactions, egui::Button::new("Cancel")).clicked() { choice = Some(3); }
            });
        });
        if response.should_close() && !self.resolving_transactions { choice = Some(3); }
        if let Some(choice) = choice {
            if choice == 3 { self.transaction_action = None; return; }
            self.resolving_transactions = true;
            for i in relevant {
                if let TabKind::Query(q) = &mut self.tabs[i].kind {
                    if q.has_pending_transaction() {
                        if choice == 2 && q.transaction_state() == crate::query_transaction::TransactionState::Unknown { q.abandon_transaction(ctx); }
                        else if choice != 2 { q.finish_transaction(ctx, choice == 1); }
                    }
                }
            }
        }
        if busy { ctx.request_repaint_after(std::time::Duration::from_millis(100)); }
    }

    // ---------- safe mode ----------

    fn gate(&mut self, g: Gated, sh: &mut Shared) {
        let (reads_only, preview) = match &g {
            Gated::Query { tab, sql } => {
                let managed = crate::query_transaction::supported(&self.cfg) && self.tab_index(*tab).is_some_and(|i| matches!(&self.tabs[i].kind, TabKind::Query(q) if !q.auto_commit));
                let reads_only = if managed { crate::query_transaction::is_managed_read_only(sql, self.cfg.driver.dialect()) } else { is_read_only(sql) };
                (reads_only, sql.clone())
            }
            Gated::Changes(id) => {
                let stmts = self.commit_preview(*id);
                (false, stmts.join(";\n"))
            }
            Gated::Script { stmts, .. } => (stmts.iter().all(|s| is_read_only(s)), stmts.join(";\n")),
        };
        if self.cfg.read_only && !reads_only {
            sh.toasts.error("This connection is read-only. Edit the connection to allow changes.");
            return;
        }
        let needs = match self.cfg.safe_mode {
            SafeMode::Silent => None,
            SafeMode::AlertAll => Some(false),
            SafeMode::AlertWrites => (!reads_only).then_some(false),
            SafeMode::PasswordAll => Some(true),
            SafeMode::PasswordWrites => (!reads_only).then_some(true),
        };
        match needs {
            None => self.run_gated(g, sh),
            Some(false) => self.modal = Some(Modal::confirm_send(preview, g, self.cfg.tag == Tag::Production)),
            Some(true) => self.modal = Some(Modal::password(preview, g)),
        }
    }

    fn open_review(&mut self, id: u64, ctx: &egui::Context) {
        let Some(i) = self.tab_index(id) else { return };
        let stmts = self.commit_preview(id);
        if self.cfg.read_only {
            self.modal = Some(Modal::Preview { title: "Read-only connection".into(), stmts, then: None });
            return;
        }
        let TabKind::Table(t) = &self.tabs[i].kind else { return };
        let items = t.review_items();
        let table = t.table();
        let incoming = t.incoming.clone();
        let d = self.cfg.driver.dialect();
        // Cascades: for each removed row, count the rows in tables that reference it.
        let deletes: Vec<Vec<(String, Cell)>> = items.iter().filter(|it| it.kind == super::table_tab::ReviewKind::Remove).map(|it| it.key.clone()).collect();
        let impact_task = if deletes.is_empty() || incoming.is_empty() {
            None
        } else {
            let incoming = incoming.clone();
            self.session.as_ref().map(|s| {
                s.spawn(ctx, move |drv| async move {
                    let mut out = Vec::new();
                    let mut drv = drv.lock().await;
                    for key in &deletes {
                        for rel in &incoming {
                            let Some((_, Some(v))) = key.iter().find(|(c, _)| *c == rel.ref_column) else { continue };
                            let child = TableRef { schema: rel.schema.clone(), name: rel.table.clone() };
                            let sql = format!("SELECT COUNT(*) FROM {} WHERE {} = {}", sqlgen::qualified(d, &child), sqlgen::quote_ident(d, &rel.column), sqlgen::lit(d, v));
                            let n = drv.query_one(&sql).await.ok().and_then(|r| r.cell(0, 0).and_then(|s| s.parse::<f64>().ok())).unwrap_or(0.0) as u64;
                            if n == 0 {
                                continue;
                            }
                            let rows = format!("{n} {} row{}", rel.table, if n == 1 { "" } else { "s" });
                            out.push(match rel.on_delete.as_str() {
                                "CASCADE" => (true, format!("Removing {} = {v} also deletes {rows} (ON DELETE CASCADE)", rel.ref_column)),
                                "SET NULL" => (true, format!("Removing {} = {v} sets {}.{} to NULL on {rows}", rel.ref_column, rel.table, rel.column)),
                                _ => (true, format!("{rows} still point at {} = {v}; the delete will fail unless they go first ({})", rel.ref_column, if rel.on_delete.is_empty() { "NO ACTION" } else { rel.on_delete.as_str() })),
                            });
                        }
                    }
                    Ok(out)
                })
            })
        };
        let mut impact = Vec::new();
        if !incoming.is_empty() {
            let names: Vec<String> = incoming.iter().map(|r| r.table.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            impact.push((false, format!("Referenced by {}", names.join(", "))));
        }
        self.modal = Some(Modal::Review(Box::new(dialogs::ReviewState { tab: id, table, items, stmts, view: dialogs::ReviewView::Rows, impact, impact_task, confirm: String::new(), password: String::new(), error: None })));
    }

    fn commit_preview(&self, id: u64) -> Vec<String> {
        let Some(i) = self.tab_index(id) else { return vec![] };
        let kind = self.cfg.driver;
        match &self.tabs[i].kind {
            TabKind::Table(t) => {
                let mut v = t.structure_sql(kind.dialect());
                v.extend(t.preview_statements(kind));
                v
            }
            _ => vec![],
        }
    }

    fn run_gated(&mut self, g: Gated, sh: &mut Shared) {
        let Some(session) = self.session.clone() else { return };
        let ctx = sh_ctx();
        let mut actions = Vec::new();
        match g {
            Gated::Query { tab, sql } => {
                if self.transaction_action.is_some() || !self.context_ready { return; }
                let mut cfg = self.cfg.clone();
                cfg.database = self.current_db.clone();
                let schema = self.schema.clone();
                if let Some(i) = self.tab_index(tab) {
                    if let TabKind::Query(q) = &mut self.tabs[i].kind {
                        let cx = TabCtx { ctx: &ctx, session: &session, settings: sh.settings, store: sh.store, actions: &mut actions };
                        q.start(sql, &cx, cfg, schema);
                    }
                }
            }
            Gated::Changes(id) => {
                if let Some(i) = self.tab_index(id) {
                    if let TabKind::Table(t) = &mut self.tabs[i].kind {
                        let structure = t.structure_sql(session.dialect());
                        if !structure.is_empty() {
                            for s in &structure {
                                session.log(s.clone(), true);
                            }
                            let stmts = structure.clone();
                            self.script_task = Some((
                                "Structure updated".into(),
                                false,
                                session.spawn(&ctx, move |d| async move {
                                    let mut d = d.lock().await;
                                    for s in &stmts {
                                        d.execute(s).await?;
                                    }
                                    Ok(())
                                }),
                            ));
                        }
                        if !t.pending.is_empty() {
                            let cx = TabCtx { ctx: &ctx, session: &session, settings: sh.settings, store: sh.store, actions: &mut actions };
                            t.start_commit(&cx);
                        }
                    }
                }
            }
            Gated::Script { stmts, label, refresh } => {
                for s in &stmts {
                    session.log(s.clone(), true);
                }
                self.script_task = Some((
                    label,
                    refresh,
                    session.spawn(&ctx, move |d| async move {
                        let mut d = d.lock().await;
                        for s in &stmts {
                            d.execute(s).await?;
                        }
                        Ok(())
                    }),
                ));
            }
        }
        for a in actions {
            self.handle(a, sh, &ctx);
        }
    }

    // ---------- actions ----------

    fn handle(&mut self, a: WsAction, sh: &mut Shared, ctx: &egui::Context) {
        match a {
            WsAction::SetAutoCommit { tab, enabled } => {
                let action = TransactionAction::AutoCommit(tab, enabled);
                if !self.defer_transaction_action(action.clone()) { self.apply_transaction_action(action, ctx, sh); }
            }
            WsAction::ResolveUncertain(tab) => { self.transaction_action = Some(TransactionAction::Abandon(tab)); }
            WsAction::Toast(k, t) => sh.toasts.push(k, t),
            WsAction::OpenDefinitionSql(object) => {
                if let Some(session) = &self.session {
                    self.definition_task = Some(session.spawn(ctx, move |driver| async move {
                        let sql = driver.lock().await.ddl(&object).await?;
                        Ok((object, sql))
                    }));
                }
            }
            WsAction::OpenObject { obj, structure, new_tab } => self.open_object(obj, structure, new_tab, sh.settings),
            WsAction::OpenTableFiltered { table, column, value } => {
                let kind = self.objects.iter().find(|o| o.name == table.name && o.schema == table.schema).map(|o| o.kind).unwrap_or(ObjectKind::Table);
                let obj = DbObject { parent: None, arguments: None, schema: table.schema, name: table.name, kind };
                self.open_object(obj, false, true, sh.settings);
                if let Some(Tab { kind: TabKind::Table(t), .. }) = self.tabs.get_mut(self.active) {
                    let f = match value {
                        Some(v) => Filter { column: Some(column), op: FilterOp::Eq, value: v, ..Default::default() },
                        None => Filter { column: Some(column), op: FilterOp::IsNull, ..Default::default() },
                    };
                    t.req.filters.clear();
                    t.add_filter(f);
                    if let Some(s) = self.session.clone() {
                        let mut acts = Vec::new();
                        let cx = TabCtx { ctx, session: &s, settings: sh.settings, store: sh.store, actions: &mut acts };
                        t.ensure_loaded(&cx);
                        t.reload(&cx);
                    }
                }
            }
            WsAction::OpenQuery { sql, title, run } => {
                let id = self.open_query(sql.clone(), title);
                if run {
                    self.handle(WsAction::RunQuery { tab_id: id, sql }, sh, ctx);
                }
            }
            WsAction::OpenSqlFile => {
                if let Some(path) = rfd::FileDialog::new().add_filter("SQL", crate::export::SQL_FILE_EXTENSIONS).pick_file() {
                    self.handle(WsAction::OpenSqlFilePath(path), sh, ctx);
                }
            }
            WsAction::OpenSqlFilePath(path) => match crate::export::read_sql_file(&path) {
                Ok(sql) => {
                    self.open_sql_in_editor(Some(path), sql);
                }
                Err(e) => sh.toasts.error(format!("Couldn't open SQL file: {e:#}")),
            },
            WsAction::OpenSqlInEditor { path, sql } => {
                self.open_sql_in_editor(path, sql);
            }
            WsAction::RunQuery { tab_id, sql } => {
                if !self.context_ready { sh.toasts.info("Wait for the database connection to finish loading"); return; }
                if sql.trim().is_empty() {
                    return;
                }
                let params = if sh.settings.enable_query_params && !matches!(self.cfg.driver.dialect(), Dialect::Mongo | Dialect::Redis) { query_tab::param_names(&sql) } else { vec![] };
                if params.is_empty() {
                    self.gate(Gated::Query { tab: tab_id, sql }, sh);
                } else {
                    self.modal = Some(Modal::Params { tab: tab_id, sql, values: params.into_iter().map(|p| (p, String::new())).collect() });
                }
            }
            WsAction::RunScript { stmts, label, refresh } => self.gate(Gated::Script { stmts, label, refresh }, sh),
            WsAction::Gate(g) => self.gate(g, sh),
            WsAction::RequestCommit(id) => {
                if self.commit_preview(id).is_empty() {
                    return;
                }
                // Production writes always go through the review sheet.
                if self.cfg.tag == Tag::Production || self.cfg.safe_mode != SafeMode::Silent {
                    self.open_review(id, ctx);
                } else {
                    self.gate(Gated::Changes(id), sh);
                }
            }
            WsAction::PreviewCommit(id) => self.open_review(id, ctx),
            WsAction::SaveQuery(id) => {
                if let Some(i) = self.tab_index(id) {
                    if let TabKind::Query(q) = &mut self.tabs[i].kind {
                        if let Some(path) = q.file_path.clone() {
                            match crate::export::write_sql_file(&path, &q.sql) {
                                Ok(()) => {
                                    q.dirty = false;
                                    sh.toasts.success(format!("Saved {}", q.title));
                                }
                                Err(e) => sh.toasts.error(format!("Couldn't save file: {e:#}")),
                            }
                            return;
                        }
                        if let Some(sid) = q.saved_id {
                            if let Some(sq) = sh.queries.iter_mut().find(|s| s.id == sid) {
                                sq.sql = q.sql.clone();
                                sq.updated_at = chrono::Utc::now();
                                q.dirty = false;
                                let _ = sh.store.save_queries(sh.queries);
                                sh.toasts.success("Query saved");
                                return;
                            }
                        }
                        self.modal = Some(Modal::SaveQuery { tab: id, name: q.title.clone(), shared: false });
                    }
                }
            }
            WsAction::SaveQueryAsFile(id) => {
                let Some(i) = self.tab_index(id) else { return };
                let TabKind::Query(q) = &self.tabs[i].kind else { return };
                let default_name = q
                    .file_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}.sql", q.title.replace(['/', '\\', ':'], "_")));
                let Some(path) = rfd::FileDialog::new().add_filter("SQL", &["sql"]).set_file_name(default_name).save_file() else { return };
                let sql = q.sql.clone();
                match crate::export::write_sql_file(&path, &sql) {
                    Ok(()) => {
                        if let TabKind::Query(q) = &mut self.tabs[i].kind {
                            let title = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()).unwrap_or("script.sql").to_string();
                            q.file_path = Some(path);
                            q.title = title;
                            q.saved_id = None;
                            q.dirty = false;
                            sh.toasts.success(format!("Saved {}", q.title));
                        }
                    }
                    Err(e) => sh.toasts.error(format!("Couldn't save file: {e:#}")),
                }
            }
            WsAction::ReloadSqlFile(id) => {
                let Some(i) = self.tab_index(id) else { return };
                let Some(path) = (match &self.tabs[i].kind {
                    TabKind::Query(q) => q.file_path.clone(),
                    _ => None,
                }) else { return };
                match crate::export::read_sql_file(&path) {
                    Ok(sql) => {
                        if let TabKind::Query(q) = &mut self.tabs[i].kind {
                            q.attach_file(path, sql);
                            sh.toasts.success(format!("Reloaded {}", q.title));
                        }
                    }
                    Err(e) => sh.toasts.error(format!("Couldn't reload file: {e:#}")),
                }
            }
            WsAction::ExportTable(t, req) => self.modal = Some(Modal::export_table(t, req, sh.settings.csv_delimiter)),
            WsAction::ExportResult { columns, rows } => self.modal = Some(Modal::export_rows(columns, rows, sh.settings.csv_delimiter)),
            WsAction::QuickLookText { title, text } => self.modal = Some(Modal::QuickLook { title, viewer: Box::new(super::viewer::ValueViewer::new(text)) }),
            WsAction::RecordHistory { sql, elapsed_ms, ok } => {
                let refresh = ok && crate::db::statements(&sql).iter().any(|statement| {
                    let keyword = statement.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
                    matches!(keyword.as_str(), "CREATE" | "ALTER" | "DROP")
                });
                let e = HistoryEntry { at: chrono::Utc::now(), database: self.current_db.clone(), sql, elapsed_ms, ok };
                sh.store.append_history(self.cfg.id, &e);
                self.history.push(e);
                if refresh { self.load_objects(ctx); }
            }
            WsAction::RefreshObjects => self.load_objects(ctx),
            WsAction::LoadCompletionCatalog(database) => {
                if !self.context_ready || self.completion_task.is_some() || self.cfg.driver.dialect() != Dialect::SqlServer { return; }
                let Some(database) = self.databases.iter().find(|name| name.eq_ignore_ascii_case(&database))
                    .or_else(|| self.current_db.eq_ignore_ascii_case(&database).then_some(&self.current_db)).cloned() else { return };
                if self.catalog.namespaces.contains_key(&vec![database.to_lowercase()]) || self.catalog.failed_databases.contains(&database.to_lowercase()) { return; }
                let Some(session) = &self.session else { return };
                let sql = meta::sqlserver_completion_sql(&database);
                self.completion_task = Some((database, session.spawn(ctx, move |driver| async move { driver.lock().await.query_one(&sql).await })));
            }
            WsAction::SwitchDatabase(db) => {
                if self.defer_transaction_action(TransactionAction::Database(db.clone())) { return; }
                self.reset_query_connections();
                self.schema.clear();
                self.tabs.retain(|t| !matches!(t.kind, TabKind::Table(_) | TabKind::Diagram(_)));
                self.active = 0;
                self.load_init(ctx, Some(db));
            }
            WsAction::SwitchSchema(s) => {
                if self.defer_transaction_action(TransactionAction::Schema(s.clone())) { return; }
                self.reset_query_connections();
                self.schema = s;
                self.load_objects(ctx);
            }
            WsAction::ToggleRowDetail => self.right = if self.right == RightPanel::RowDetail { RightPanel::None } else { RightPanel::RowDetail },
            WsAction::ShowModal(m) => self.modal = Some(*m),
            WsAction::OpenAdmin(kind) => {
                if let Some(i) = self.tabs.iter().position(|t| matches!(&t.kind, TabKind::Admin(a) if a.kind == kind)) {
                    self.active = i;
                    return;
                }
                let id = self.new_id();
                self.tabs.push(Tab { id, kind: TabKind::Admin(Box::new(AdminTab { id, kind, data: QueryResult::default(), rows: vec![], task: None, grid: GridState::default(), error: None, auto_refresh: false, last: Instant::now() })) });
                self.active = self.tabs.len() - 1;
            }
            WsAction::OpenMetrics(board) => {
                let id = self.new_id();
                let board_id = match board {
                    Some(b) => b,
                    None => {
                        let b = MetricsBoard { id: uuid::Uuid::new_v4(), connection: self.cfg.id, name: "New board".into(), refresh_secs: 0, widgets: vec![] };
                        let bid = b.id;
                        sh.boards.push(b);
                        let _ = sh.store.save_boards(sh.boards);
                        bid
                    }
                };
                if let Some(i) = self.tabs.iter().position(|t| matches!(&t.kind, TabKind::Metrics(m) if m.board == board_id)) {
                    self.active = i;
                    return;
                }
                let name = sh.boards.iter().find(|b| b.id == board_id).map(|b| b.name.clone()).unwrap_or_default();
                self.tabs.push(Tab { id, kind: TabKind::Metrics(Box::new(MetricsTab::new(id, board_id, name))) });
                self.active = self.tabs.len() - 1;
            }
            WsAction::OpenDiagram => {
                if let Some(i) = self.tabs.iter().position(|t| matches!(t.kind, TabKind::Diagram(_))) {
                    self.active = i;
                    return;
                }
                let id = self.new_id();
                let tables: Vec<DbObject> = self.objects.iter().filter(|o| o.kind == ObjectKind::Table).cloned().collect();
                self.tabs.push(Tab { id, kind: TabKind::Diagram(Box::new(DiagramTab::new(self.schema.clone(), tables))) });
                self.active = self.tabs.len() - 1;
            }
            WsAction::KillProcess(pid) => {
                if let Some(s) = &self.session {
                    s.log(format!("-- kill {pid}"), true);
                    self.kill_task = Some(s.spawn(ctx, move |d| async move { d.lock().await.kill_process(&pid).await }));
                }
            }
        }
    }

    // ---------- UI ----------

    pub fn ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared) {
        let ctx = ui.ctx().clone();
        set_sh_ctx(&ctx);
        self.poll(&ctx, sh);
        if let Some(session) = self.session.clone() {
            let mut completed_actions = Vec::new();
            for tab in &mut self.tabs {
                if let TabKind::Query(q) = &mut tab.kind {
                    let mut cx = TabCtx { ctx: &ctx, session: &session, settings: sh.settings, store: sh.store, actions: &mut completed_actions };
                    q.poll(&mut cx);
                }
            }
            for action in completed_actions { self.handle(action, sh, &ctx); }
        }
        let mut actions: Vec<WsAction> = Vec::new();

        if !cfg!(target_os = "macos") { self.menu_bar_ui(ui, sh, &mut actions); }
        self.header_ui(ui, sh, &mut actions);

        if self.session.is_none() {
            self.connecting_ui(ui, sh);
            return;
        }
        let session = self.session.clone().expect("session checked above");

        if self.console {
            egui::Panel::bottom(egui::Id::unique(("console", self.cfg.id)))
                .resizable(true)
                .default_size(190.0)
                .frame(flat_panel(12))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    console_ui(ui, &session);
                });
        }

        let narrow = ui.available_width() < 1120.0;
        egui::Panel::left(egui::Id::unique(("explorer-panel-v2", self.cfg.id)))
            .resizable(true)
            .default_size(264.0)
            .min_size(220.0)
            .max_size(if narrow { 252.0 } else { 360.0 })
            .frame(flat_panel(12))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.sidebar_ui(ui, sh, &mut actions);
            });

        if self.right != RightPanel::None && !narrow {
            egui::Panel::right(egui::Id::unique(("right", self.cfg.id)))
                .resizable(true)
                .default_size(304.0)
                .min_size(260.0)
                .frame(flat_panel(12))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    self.right_ui(ui, sh, &session, &mut actions);
                });
        }

        egui::CentralPanel::default().frame(egui::Frame::new().fill(p().content)).show(ui, |ui| {
            egui::Frame::new().fill(p().sidebar).show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.tab_bar_ui(ui, sh, &mut actions);
            });
            egui::Frame::new().show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if self.tabs.is_empty() {
                    empty_state(ui, Icon::Table, "Nothing open", "Pick a table in the explorer, or press ⌘T for a new query");
                    return;
                }
                let catalog = self.catalog.clone();
                let active = self.active.min(self.tabs.len() - 1);
                let mut cx = TabCtx { ctx: &ctx, session: &session, settings: sh.settings, store: sh.store, actions: &mut actions };
                match &mut self.tabs[active].kind {
                    TabKind::Table(t) => t.ui(ui, &mut cx, &catalog),
                    TabKind::Query(q) => q.ui(ui, &mut cx, &catalog, self.context_ready),
                    TabKind::Admin(a) => admin_ui(a, ui, &mut cx),
                    TabKind::Metrics(m) => m.ui(ui, &mut cx, sh.boards, sh.store),
                    TabKind::Diagram(d) => d.ui(ui, &mut cx),
                }
            });
        });

        if narrow && self.right != RightPanel::None {
            let mut open = true;
            egui::Window::new(if self.right == RightPanel::Assistant { "Assistant" } else { "Inspector" })
                .id(egui::Id::unique(("compact-inspector", self.cfg.id)))
                .open(&mut open)
                .frame(egui::Frame::window(ui.style()).fill(p().sidebar))
                .anchor(egui::Align2::RIGHT_TOP, vec2(-16.0, 116.0))
                .max_height((ctx.content_rect().height() - 144.0).max(200.0))
                .default_width(320.0)
                .max_width((ctx.content_rect().width() - 48.0).max(260.0))
                .vscroll(true)
                .show(&ctx, |ui| self.right_ui(ui, sh, &session, &mut actions));
            if !open { self.right = RightPanel::None; }
        }

        if self.transaction_action.is_none() {
            self.shortcuts(&ctx, sh, &mut actions);
            self.script_step(&ctx, sh, &mut actions);
        }

        if let Some(mut m) = self.modal.take() {
            let info = dialogs::ModalInfo { session: &session, cfg: &self.cfg, current_db: &self.current_db, objects: &self.objects, databases: &self.databases, queries: sh.queries };
            match dialogs::show(&mut m, &ctx, &info) {
                ModalOutcome::Keep => self.modal = Some(m),
                ModalOutcome::Close => {}
                ModalOutcome::Approved(g) => self.run_gated(g, sh),
                ModalOutcome::Actions(list) => actions.extend(list),
                ModalOutcome::SaveQuery { tab, name, shared } => {
                    if let Some(i) = self.tab_index(tab) {
                        if let TabKind::Query(q) = &mut self.tabs[i].kind {
                            let sq = SavedQuery { id: uuid::Uuid::new_v4(), name: name.clone(), sql: q.sql.clone(), connection: if shared { None } else { Some(self.cfg.id) }, favorite: true, updated_at: chrono::Utc::now() };
                            q.saved_id = Some(sq.id);
                            q.title = name;
                            q.dirty = false;
                            sh.queries.push(sq);
                            let _ = sh.store.save_queries(sh.queries);
                            sh.toasts.success("Saved to Queries");
                        }
                    }
                }
                ModalOutcome::Toast(k, t) => sh.toasts.push(k, t),
            }
        }

        let (hovered_files, dropped_files) = ctx.input(|i| (i.raw.hovered_files.clone(), i.raw.dropped_files.clone()));
        if !hovered_files.is_empty() {
            let pal = p();
            let rect = ctx.content_rect().shrink(24.0);
            egui::Area::new(egui::Id::unique(("sql-drop-overlay", self.cfg.id)))
                .order(egui::Order::Foreground)
                .fixed_pos(rect.min)
                .interactable(false)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(pal.surface.r(), pal.surface.g(), pal.surface.b(), 230))
                        .stroke(egui::Stroke::new(2.0, pal.accent))
                        .corner_radius(egui::CornerRadius::same(14))
                        .show(ui, |ui| {
                            ui.set_min_size(rect.size());
                            ui.centered_and_justified(|ui| {
                                ui.label(RichText::new("Drop SQL file to open in editor").size(18.0).strong().color(pal.text));
                            });
                        });
                });
        }
        for file in dropped_files {
            let path = file.path();
            if crate::export::is_sql_script_path(path) {
                actions.push(WsAction::OpenSqlFilePath(path.to_path_buf()));
            } else {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
                actions.push(WsAction::Toast(ToastKind::Info, format!("Unsupported file type: {name}")));
            }
        }

        for a in actions {
            self.handle(a, sh, &ctx);
        }
        self.transaction_dialog(&ctx, sh);
    }

    /// Replays one STRATA_SCRIPT step every ~0.7 s once the connection is idle. Steps:
    /// `open:TABLE`, `view:data|structure|relations|profile`, `select:ROW`, `inspect`, `edit:ROW:COL:VALUE`,
    /// `celledit:ROW:COL`, `delete:ROW`, `insert`, `review`, `graph`, `er`, `node:TABLE`, `query:SQL`, `assistant`, `console`,
    /// `connection` (edit form), `settings`, `board` (first metrics board), `schemas` (schema menu), `connmenu` (connection menu), `cellmenu` (grid cell menu), `tablemenu` (sidebar table menu), `search` (Open anything).
    fn script_step(&mut self, ctx: &egui::Context, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        if self.script.is_empty() {
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
        let busy = self.init_task.is_some() || self.objects_task.is_some() || self.tabs.get(self.active).map(|t| matches!(&t.kind, TabKind::Table(tt) if tt.is_busy())).unwrap_or(false);
        if busy || self.script_at.elapsed().as_millis() < 700 {
            return;
        }
        self.script_at = Instant::now();
        let Some(step) = self.script.pop_front() else { return };
        let (cmd, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
        match cmd {
            "open" => {
                if let Some(o) = self.objects.iter().find(|o| o.name == arg).cloned() {
                    self.open_object(o, false, true, sh.settings);
                }
            }
            "window" => {
                if let Some((w, h)) = arg.split_once('x') {
                    if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(w, h)));
                    }
                }
            }
            "graph" => actions.push(WsAction::OpenDiagram),
            "query" => actions.push(WsAction::OpenQuery { sql: arg.replace("|", ";\n"), title: None, run: true }),
            "tablemenu" => { ctx.data_mut(|d| d.insert_temp(egui::Id::unique("script-open-tablemenu"), true)); }
            "search" => self.modal = Some(Modal::open_anything()),
            "inspect" => self.right = RightPanel::RowDetail,
            "assistant" => self.right = RightPanel::Assistant,
            "console" => self.console = !self.console,
            "connection" => *sh.edit_connection = Some(self.cfg.id),
            "settings" => *sh.open_settings = true,
            "schemas" => { ctx.data_mut(|d| d.insert_temp(egui::Id::unique("script-open-schemas"), true)); }
            "connmenu" => { ctx.data_mut(|d| d.insert_temp(egui::Id::unique("script-open-connmenu"), true)); }
            "cellmenu" => { ctx.data_mut(|d| d.insert_temp(egui::Id::unique("script-open-cellmenu"), true)); }
            "board" => actions.push(WsAction::OpenMetrics(sh.boards.iter().find(|b| b.connection == self.cfg.id).or(sh.boards.first()).map(|b| b.id))),
            "review" => {
                if let Some(t) = self.tabs.get(self.active) {
                    actions.push(WsAction::PreviewCommit(t.id));
                }
            }
            "er" | "node" => {
                if let Some(TabKind::Diagram(d)) = self.tabs.get_mut(self.active).map(|t| &mut t.kind) {
                    if cmd == "er" {
                        d.set_er();
                    } else {
                        d.select_named(arg);
                    }
                }
            }
            _ => {
                let Some(TabKind::Table(t)) = self.tabs.get_mut(self.active).map(|t| &mut t.kind) else { return };
                let mut parts = arg.splitn(3, ':');
                let row: usize = parts.next().and_then(|r| r.parse().ok()).unwrap_or(0);
                match cmd {
                    "view" => {
                        t.view = match arg {
                            "structure" => TableView::Structure,
                            "relations" => TableView::Relations,
                            "profile" => TableView::Profile,
                            _ => TableView::Data,
                        }
                    }
                    "select" => t.grid.select_row(row),
                    "celledit" => t.script_begin_edit(row, parts.next().unwrap_or("")),
                    "delete" => {
                        t.grid.select_row(row);
                        t.delete_selected();
                    }
                    "insert" => t.insert_row(),
                    "edit" => {
                        let (col, value) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                        t.script_edit(row, col, value);
                    }
                    _ => {}
                }
            }
        }
    }

    /// A hairline in the environment color along the window's top edge.
    fn menu_bar_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        egui::Panel::top(egui::Id::unique(("workspace-menubar", self.cfg.id)))
            .exact_size(32.0).show_separator_line(false)
            .frame(egui::Frame::new().fill(p().window).inner_margin(egui::Margin { left: if cfg!(target_os = "macos") { 88 } else { 12 }, right: 12, top: 2, bottom: 2 }))
            .show(ui, |ui| {
                egui::MenuBar::new().ui(ui, |ui| {
                    ui.menu_button("File", |ui| {
                        if ui.button("New window  Ctrl+Shift+N").clicked() { *sh.app_request = Some(AppRequest::NewWindow); ui.close(); }
                        if ui.button("New connection…").clicked() { *sh.show_home = true; ui.close(); }
                        if ui.button("New query  ⌘T").clicked() { actions.push(WsAction::OpenQuery { sql: String::new(), title: None, run: false }); ui.close(); }
                        if ui.button("Open SQL file…  ⌘O").clicked() { actions.push(WsAction::OpenSqlFile); ui.close(); }
                        if let Some(Tab { id, kind: TabKind::Query(_) }) = self.tabs.get(self.active) {
                            if ui.button("Save SQL file as…  ⌘⇧S").clicked() { actions.push(WsAction::SaveQueryAsFile(*id)); ui.close(); }
                        }
                        if ui.button("Import data…").clicked() { actions.push(WsAction::ShowModal(Box::new(Modal::import_csv(self.schema.clone(), sh.settings.csv_delimiter)))); ui.close(); }
                        if ui.button("Export tables…").clicked() { actions.push(WsAction::ShowModal(Box::new(Modal::export_tables(self.objects.iter().filter(|o| o.kind == ObjectKind::Table).cloned().collect())))); ui.close(); }
                        ui.separator();
                        if ui.button("Settings…  ⌘,").clicked() { *sh.open_settings = true; ui.close(); }
                        if ui.button("Close connection").clicked() { *sh.workspace_command = Some(WorkspaceCommand::Close(self.cfg.id)); ui.close(); }
                    });
                    ui.menu_button("View", |ui| {
                        if ui.button("Explorer").clicked() { self.sidebar_mode = SidebarMode::Items; ui.close(); }
                        if ui.button("Saved queries").clicked() { self.sidebar_mode = SidebarMode::Queries; ui.close(); }
                        if ui.button("Query history").clicked() { self.sidebar_mode = SidebarMode::History; ui.close(); }
                        if ui.button("Inspector").clicked() { actions.push(WsAction::ToggleRowDetail); ui.close(); }
                        if ui.button("Console").clicked() { self.console = !self.console; ui.close(); }
                        if ui.button("Relationship graph").clicked() { actions.push(WsAction::OpenDiagram); ui.close(); }
                    });
                    ui.menu_button("Connections", |ui| {
                        if ui.button("All connections…").clicked() { *sh.show_home = true; ui.close(); }
                        for choice in sh.workspace_choices {
                            if ui.selectable_label(choice.id == self.cfg.id, &choice.name).clicked() { *sh.switch_workspace = Some(choice.id); ui.close(); }
                        }
                        ui.separator();
                        if ui.button("Reconnect").clicked() { *sh.workspace_command = Some(WorkspaceCommand::Reconnect(self.cfg.id)); ui.close(); }
                        if ui.button("Edit connection…").clicked() { *sh.edit_connection = Some(self.cfg.id); ui.close(); }
                    });
                    ui.menu_button("Database", |ui| self.more_menu(ui, sh, actions));
                    ui.menu_button("Query", |ui| {
                        if ui.button("Open SQL file…").clicked() { actions.push(WsAction::OpenSqlFile); ui.close(); }
                        if let Some(Tab { id, kind: TabKind::Query(q) }) = self.tabs.get(self.active) {
                            if ui.button("Run all statements").clicked() { actions.push(WsAction::RunQuery { tab_id: *id, sql: q.sql.clone() }); ui.close(); }
                            if ui.button("Save query…").clicked() { actions.push(WsAction::SaveQuery(*id)); ui.close(); }
                            if ui.button("Save as SQL file…").clicked() { actions.push(WsAction::SaveQueryAsFile(*id)); ui.close(); }
                            if q.file_path.is_some() && ui.button("Reload from disk").clicked() { actions.push(WsAction::ReloadSqlFile(*id)); ui.close(); }
                        } else { ui.label(dim("Open a query tab to run SQL")); }
                        if ui.button("Cancel running query").clicked() { self.cancel_active_query(); ui.close(); }
                    });
                    ui.menu_button("Help", |ui| {
                        if ui.button("Connection information").clicked() {
                            let version = self.session.as_ref().and_then(|s| s.server_version.clone()).unwrap_or_else(|| "Version unavailable".into());
                            actions.push(WsAction::QuickLookText { title: "Connection information".into(), text: format!("{}\n{}\nDatabase: {}\nSchema: {}\nServer: {}", self.cfg.display_name(), self.cfg.driver.label(), self.current_db, self.schema, version) }); ui.close();
                        }
                        if ui.button("Keyboard shortcuts").clicked() { actions.push(WsAction::QuickLookText { title: "Keyboard shortcuts".into(), text: "⌘T  New query\n⌘O  Open SQL file\n⌘P  Find tables and commands\n⌘K  Switch database\n⌘Enter  Run statement\n⌘Shift+Enter  Run all\n⌘S  Review changes or save query/file\n⌘Shift+S  Save SQL file as\n⌘R  Reload table\nSpace  Quick Look\nDouble-click a cell value to edit. Use the arrow to open a related row.".into() }); ui.close(); }
                        ui.separator();
                        if ui.button("Check for updates…").clicked() { *sh.app_request = Some(AppRequest::CheckForUpdates); ui.close(); }
                        if ui.button("About Strata").clicked() { *sh.app_request = Some(AppRequest::About); ui.close(); }
                    });
                });
            });
    }

    fn header_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        let pal = p();
        let left: i8 = if cfg!(target_os = "macos") { 84 } else { 12 };
        egui::Panel::top(egui::Id::unique(("header", self.cfg.id)))
            .exact_size(48.0)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(pal.sidebar).inner_margin(egui::Margin { left, right: 12, top: 0, bottom: 0 }))
            .show(ui, |ui| {
                let bar = ui.max_rect();
                ui.painter().hline(bar.x_range().expand(200.0), bar.bottom() - 0.5, egui::Stroke::new(1.0, line()));
                let bg = ui.interact(bar, egui::Id::unique(("header-drag", self.cfg.id)), egui::Sense::click_and_drag());
                if bg.drag_started() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if bg.double_clicked() {
                    let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
                }
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let (r, response) = ui.allocate_exact_size(vec2(22.0, 22.0), egui::Sense::click());
                    super::home::paint_logo(ui.painter(), r.shrink(1.0));
                    if response.on_hover_text("Launchpad").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        *sh.show_home = true;
                    }
                    self.location_ui(ui, sh, actions);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        self.header_tools_ui(ui, sh, actions);
                        ui.add_space(8.0);
                        ui.spacing_mut().item_spacing.x = 12.0;
                        self.connection_status_ui(ui);
                        // The jump field takes the middle, up to 520 px, centred in what is left.
                        let avail = ui.available_width();
                        if avail > 140.0 {
                            let (mid, _) = ui.allocate_exact_size(vec2(avail, 30.0), egui::Sense::hover());
                            let w = (avail - 24.0).min(420.0);
                            let rect = egui::Rect::from_center_size(mid.center(), vec2(w, 30.0));
                            self.jump_ui(ui, rect);
                        }
                    });
                });
            });
    }

    /// A breadcrumb button: a 30 px soft pill, 8 px sides, brighter on hover.
    fn crumb(ui: &mut egui::Ui, width: f32, paint: impl FnOnce(&egui::Painter, egui::Rect)) -> egui::Response {
        let (r, resp) = ui.allocate_exact_size(vec2(width + 4.0, 30.0), egui::Sense::click());
        let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), super::motion::FAST as f32);
        let pal = p();
        ui.painter().rect_filled(r, egui::CornerRadius::same(255), pal.control().lerp_to_gamma(pal.control_hover(), t));
        let r = r.shrink2(vec2(2.0, 0.0));
        paint(ui.painter(), r);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn location_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        let pal = p();
        // The environment bar: the connection summary in a pill filled with the environment
        // colour, so production never looks like local. Opens the connection menu.
        let conn = self.env_bar(ui);
        let conn = conn.on_hover_text(format!("{}\n{}", self.cfg.display_name(), self.cfg.subtitle()));
        if ui.ctx().data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("script-open-connmenu"))).is_some() {
            egui::Popup::open_id(ui.ctx(), egui::Popup::default_response_id(&conn));
        }
        egui::Popup::menu(&conn).show(|ui| {
            ui.set_width(260.0);
            ui.spacing_mut().item_spacing.y = 0.0;
            for choice in sh.workspace_choices {
                let active = choice.id == self.cfg.id;
                if super::form::menu_row(ui, &choice.name, active, false).clicked() {
                    if !active {
                        *sh.switch_workspace = Some(choice.id);
                    }
                    ui.close();
                }
            }
            super::form::menu_rule(ui);
            if super::form::menu_row(ui, "Open another connection…", false, false).clicked() {
                *sh.show_home = true;
                ui.close();
            }
            if super::form::menu_row(ui, "Edit connection…", false, false).clicked() {
                *sh.edit_connection = Some(self.cfg.id);
                ui.close();
            }
            if super::form::menu_row(ui, "Reconnect", false, false).clicked() {
                *sh.workspace_command = Some(WorkspaceCommand::Reconnect(self.cfg.id));
                ui.close();
            }
            if super::form::menu_row(ui, "Close connection", false, false).clicked() {
                *sh.workspace_command = Some(WorkspaceCommand::Close(self.cfg.id));
                ui.close();
            }
        });
        let has_next = self.cfg.driver != DriverKind::Sqlite || !self.schema.is_empty();
        if has_next {
            ui.label(RichText::new("/").color(pal.text_faint));
        }
        // Database crumb.
        // SQLite names its one database after the file, which the connection crumb already shows.
        let show_db = !(self.current_db.is_empty() || self.current_db == self.cfg.display_name() || self.cfg.driver == DriverKind::Sqlite);
        let db_name = if self.current_db.is_empty() { "default".to_string() } else { self.current_db.clone() };
        let db_text = super::home::ellipsize_to(ui.painter(), &db_name, egui::FontId::proportional(13.0), 160.0);
        let w = ui.painter().layout_no_wrap(db_text.clone(), egui::FontId::proportional(13.0), pal.text).size().x + 16.0;
        if show_db {
            let db_btn = Self::crumb(ui, w, |painter, r| {
                painter.text(egui::pos2(r.left() + 8.0, r.center().y), egui::Align2::LEFT_CENTER, &db_text, egui::FontId::proportional(13.0), pal.text);
            }).on_hover_text("Switch database (⌘K)");
            if db_btn.clicked() {
                self.database_picker.reset();
            }
            egui::Popup::menu(&db_btn).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                ui.set_min_width(200.0);
                if let Some(db) = self.database_picker.show(ui, &self.databases, &self.current_db) {
                    if db != self.current_db {
                        actions.push(WsAction::SwitchDatabase(db));
                    }
                    ui.close();
                }
            });
        }
        let dialect = self.cfg.driver.dialect();
        if !self.schema.is_empty() && self.schema != self.current_db && !matches!(dialect, Dialect::MySql | Dialect::ClickHouse | Dialect::Mongo) {
            if show_db {
                ui.label(RichText::new("/").color(pal.text_faint));
            }
            let schema = super::home::ellipsize_to(ui.painter(), &self.schema, egui::FontId::proportional(13.0), 120.0);
            let w = ui.painter().layout_no_wrap(schema.clone(), egui::FontId::proportional(13.0), pal.text).size().x + 16.0;
            let sb = Self::crumb(ui, w, |painter, r| {
                painter.text(egui::pos2(r.left() + 8.0, r.center().y), egui::Align2::LEFT_CENTER, &schema, egui::FontId::proportional(13.0), pal.text_dim);
            }).on_hover_text(&self.schema);
            if sb.clicked() {
                self.schema_picker.reset();
            }
            if ui.ctx().data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("script-open-schemas"))).is_some() {
                self.schema_picker.reset();
                egui::Popup::open_id(ui.ctx(), egui::Popup::default_response_id(&sb));
            }
            egui::Popup::menu(&sb).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                ui.set_min_width(180.0);
                if let Some(schema) = self.schema_picker.show(ui, &self.schemas, &self.schema) {
                    if schema != self.schema {
                        actions.push(WsAction::SwitchSchema(schema));
                    }
                    ui.close();
                }
            });
        }
    }

    /// "STAGING | PostgreSQL 16.4 : Orders API" on the environment colour, or on a soft grey pill
    /// when the connection has no environment tag.
    fn env_bar(&self, ui: &mut egui::Ui) -> egui::Response {
        let pal = p();
        let tag = self.cfg.tag;
        let tagged = tag != Tag::None;
        let ink = if tagged { Color32::from_rgb(26, 18, 6) } else { pal.text };
        let soft = ink.gamma_multiply(0.55);
        let font = mono_medium(12.0);
        let version = self.session.as_ref().and_then(|s| s.server_version.as_deref()).map(|v| short_version(self.cfg.driver.label(), v)).unwrap_or_else(|| self.cfg.driver.label().to_string());
        let mut job = egui::text::LayoutJob::default();
        let mut push = |text: &str, color: Color32| job.append(text, 0.0, egui::TextFormat::simple(font.clone(), color));
        if tagged {
            push(&tag.label().to_uppercase(), ink);
            push("  |  ", soft);
        }
        push(&version, ink);
        push("  :  ", soft);
        push(&self.cfg.display_name(), ink);
        job.wrap = egui::text::TextWrapping { max_width: 420.0, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
        let galley = ui.painter().layout_job(job);
        let (r, resp) = ui.allocate_exact_size(vec2(galley.size().x + 28.0, 30.0), egui::Sense::click());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{} connection {}", tag.label(), self.cfg.display_name())));
        let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), super::motion::FAST as f32);
        let fill = if tagged { mix(crate::theme::rgb(tag.color()), Color32::WHITE, 0.10 * t) } else { pal.control().lerp_to_gamma(pal.control_hover(), t) };
        ui.painter().rect_filled(r, egui::CornerRadius::same(255), fill);
        ui.painter().galley(egui::pos2(r.left() + 14.0, r.center().y - galley.size().y / 2.0), galley, ink);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn jump_ui(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let pal = p();
        let response = ui.interact(rect, egui::Id::unique(("jump", self.cfg.id)), egui::Sense::click());
        let t = ui.ctx().animate_bool_with_time(response.id, response.hovered(), super::motion::FAST as f32);
        ui.painter().rect_filled(rect, egui::CornerRadius::same(255), pal.control().lerp_to_gamma(pal.control_hover(), t));
        paint_icon(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 18.0, rect.center().y), vec2(16.0, 16.0)), Icon::Search, pal.text_faint);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Jump to anything"));
        let shortcut = if cfg!(target_os = "macos") { "⌘P" } else { "Ctrl+P" };
        let painter = ui.painter_at(rect.shrink2(vec2(34.0, 0.0)));
        painter.text(egui::pos2(rect.left() + 34.0, rect.center().y), egui::Align2::LEFT_CENTER, "Jump to a table, query or column", egui::FontId::proportional(13.0), pal.text_faint);
        ui.painter().text(egui::pos2(rect.right() - 10.0, rect.center().y), egui::Align2::RIGHT_CENTER, shortcut, egui::FontId::monospace(12.0), pal.text_faint);
        if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            self.modal = Some(Modal::open_anything());
        }
    }

    fn header_tools_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        if tool_button(ui, Icon::Contrast, "Switch between the dark and light theme", false).clicked() {
            *sh.app_request = Some(AppRequest::ToggleTheme);
        }
        if self.session.is_none() {
            return;
        }
        if tool_button(ui, Icon::Sidebar, "Row inspector", self.right == RightPanel::RowDetail).clicked() {
            actions.push(WsAction::ToggleRowDetail);
        }
        if tool_button(ui, Icon::Sparkle, "Assistant", self.right == RightPanel::Assistant).clicked() {
            self.right = if self.right == RightPanel::Assistant { RightPanel::None } else { RightPanel::Assistant };
        }
        if tool_button(ui, Icon::Terminal, "Console (⌘⇧C)", self.console).clicked() {
            self.console = !self.console;
        }
        let more = tool_button(ui, Icon::More, "More actions", false);
        egui::Popup::menu(&more).show(|ui| self.more_menu(ui, sh, actions));
    }

    fn connection_status_ui(&mut self, ui: &mut egui::Ui) {
        let pal = p();
        // Write mode reads as a quiet crumb; its menu sets the safe mode.
        let label = match self.cfg.safe_mode {
            SafeMode::Silent if self.cfg.read_only => "Read-only",
            SafeMode::Silent => "Direct writes",
            SafeMode::AlertAll | SafeMode::AlertWrites => "Staged writes",
            SafeMode::PasswordAll | SafeMode::PasswordWrites => "Password writes",
        };
        let w = ui.painter().layout_no_wrap(label.to_string(), egui::FontId::proportional(13.0), pal.text).size().x + 16.0;
        let chip = Self::crumb(ui, w, |painter, r| {
            painter.text(egui::pos2(r.left() + 8.0, r.center().y), egui::Align2::LEFT_CENTER, label, egui::FontId::proportional(13.0), pal.text_dim);
        }).on_hover_text("Write mode for this connection");
        egui::Popup::menu(&chip).show(|ui| {
            ui.set_min_width(300.0);
            for mode in SafeMode::ALL {
                if ui.selectable_label(self.cfg.safe_mode == mode, mode.label()).clicked() {
                    self.cfg.safe_mode = mode;
                    ui.close();
                }
            }
        });
        let (dot, text) = match self.status {
            ConnState::Connected => (pal.success, self.latency_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "online".into())),
            ConnState::Connecting => (pal.warning, "connecting".into()),
            ConnState::Failed => (pal.danger, "failed".into()),
            ConnState::Lost => (pal.danger, "lost".into()),
        };
        let g = ui.painter().layout_no_wrap(text, egui::FontId::monospace(12.0), pal.text_dim);
        let (r, resp) = ui.allocate_exact_size(vec2(g.size().x + 32.0, 30.0), egui::Sense::hover());
        ui.painter().rect_filled(r, egui::CornerRadius::same(255), pal.control());
        ui.painter().circle_filled(egui::pos2(r.left() + 14.0, r.center().y), 3.5, dot);
        ui.painter().galley(egui::pos2(r.left() + 22.0, r.center().y - g.size().y / 2.0), g, pal.text_dim);
        resp.on_hover_text(if self.cfg.ssh.enabled { format!("Through SSH {}", self.cfg.ssh.host) } else { self.cfg.subtitle() });
    }

    fn more_menu(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        egui::ScrollArea::vertical().max_height((ui.ctx().content_rect().height() - 80.0).max(200.0)).show(ui, |ui| self.more_menu_contents(ui, sh, actions));
    }

    fn more_menu_contents(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        ui.set_min_width(240.0);
        let Some(s) = self.session.clone() else { return };
        let d = s.dialect();
        fn item(ui: &mut egui::Ui, actions: &mut Vec<WsAction>, label: &str, a: WsAction) {
            if ui.button(label).clicked() {
                actions.push(a);
                ui.close();
            }
        }
        item(ui, actions, "New query  ⌘T", WsAction::OpenQuery { sql: String::new(), title: None, run: false });
        item(ui, actions, "Open SQL file…  ⌘O", WsAction::OpenSqlFile);
        item(ui, actions, "Relationship graph", WsAction::OpenDiagram);
        ui.menu_button("Metrics boards", |ui| {
            for b in sh.boards.iter().filter(|b| b.connection == self.cfg.id) {
                if ui.button(&b.name).clicked() {
                    actions.push(WsAction::OpenMetrics(Some(b.id)));
                    ui.close();
                }
            }
            if ui.button("+ New board").clicked() {
                actions.push(WsAction::OpenMetrics(None));
                ui.close();
            }
        });
        ui.separator();
        item(ui, actions, "Import from CSV…", WsAction::ShowModal(Box::new(Modal::import_csv(self.schema.clone(), sh.settings.csv_delimiter))));
        item(ui, actions, "Import from JSON…", WsAction::ShowModal(Box::new(Modal::import_json(self.schema.clone()))));
        item(ui, actions, "Import SQL dump…", WsAction::ShowModal(Box::new(Modal::import_sql())));
        item(ui, actions, "Export tables…", WsAction::ShowModal(Box::new(Modal::export_tables(self.objects.iter().filter(|o| o.kind == ObjectKind::Table).cloned().collect()))));
        if !matches!(d, Dialect::Redis | Dialect::Mongo | Dialect::Elastic) {
            ui.separator();
            item(ui, actions, "Backup database…", WsAction::ShowModal(Box::new(Modal::backup(self.current_db.clone()))));
            item(ui, actions, "Restore database…", WsAction::ShowModal(Box::new(Modal::restore(self.current_db.clone()))));
        }
        ui.separator();
        if meta::supports(d, StructureFeature::Databases) && !matches!(d, Dialect::Redis) {
            item(ui, actions, "New database…", WsAction::ShowModal(Box::new(Modal::NewDatabase { name: String::new(), encoding: String::new() })));
        }
        if d == Dialect::Postgres || d == Dialect::SqlServer {
            item(ui, actions, "New schema…", WsAction::ShowModal(Box::new(Modal::NewSchema { name: String::new() })));
        }
        if !matches!(d, Dialect::Redis | Dialect::Elastic) {
            item(ui, actions, "New table…", WsAction::ShowModal(Box::new(Modal::create_table(self.schema.clone(), d))));
        }
        for kind in crate::db::objects::supported(d) {
            item(ui, actions, &format!("New {}…", crate::db::objects::label(kind).to_lowercase()), WsAction::ShowModal(Box::new(Modal::CreateObject(Box::new(crate::db::objects::ObjectDraft::new(kind, self.schema.clone()))))));
        }
        ui.separator();
        item(ui, actions, "Process list", WsAction::OpenAdmin(AdminKind::Processes));
        if !matches!(d, Dialect::Sqlite | Dialect::Redis | Dialect::Elastic) {
            item(ui, actions, "Users & roles", WsAction::OpenAdmin(AdminKind::Users));
        }
        ui.separator();
        if ui.button("Copy connection URL").clicked() {
            ui.ctx().copy_text(self.cfg.to_url(false));
            ui.close();
        }
        if ui.button("Edit connection…").clicked() {
            *sh.edit_connection = Some(self.cfg.id);
            ui.close();
        }
    }

    fn connecting_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared) {
        let pal = p();
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.22);
                ui.allocate_ui(vec2(520.0, 320.0), |ui| {
                    glass_frame().inner_margin(egui::Margin::same(28)).show(ui, |ui| {
                        ui.set_width(464.0);
                        ui.vertical_centered(|ui| {
                            super::driver_tile(ui, self.cfg.driver, 54.0);
                            ui.add_space(12.0);
                            ui.label(title(self.cfg.display_name(), 20.0));
                            ui.label(dim(self.cfg.subtitle()));
                            ui.add_space(16.0);
                            if let Some(err) = self.connect_error.clone() {
                                egui::Frame::new().fill(pal.danger.gamma_multiply(0.12)).corner_radius(egui::CornerRadius::same(10)).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(RichText::new("Can't connect").font(semibold(13.0)).color(readable_on_tint(pal.danger)));
                                    ui.add(egui::Label::new(RichText::new(&err).monospace().size(12.0).color(pal.text)).wrap());
                                });
                                ui.add_space(14.0);
                                ui.horizontal(|ui| {
                                    ui.add_space((ui.available_width() - 230.0).max(0.0) / 2.0);
                                    if primary_button(ui, "  Try again  ").clicked() {
                                        self.connect(&ctx);
                                    }
                                    if secondary_button(ui, "  Edit connection  ").clicked() {
                                        *sh.edit_connection = Some(self.cfg.id);
                                    }
                                });
                            } else {
                                ui.add(egui::Spinner::new().size(22.0).color(pal.accent));
                                ui.add_space(6.0);
                                ui.label(faint(if self.cfg.ssh.enabled { "Opening the SSH tunnel and connecting…" } else { "Connecting…" }));
                            }
                        });
                    });
                });
            });
        });
    }

    fn sidebar_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut mode = self.sidebar_mode;
        super::form::seg_well(ui, &mut mode, &[(SidebarMode::Items, "Tables"), (SidebarMode::Queries, "Queries"), (SidebarMode::History, "History")], ui.available_width());
        self.sidebar_mode = mode;
        ui.add_space(12.0);
        match self.sidebar_mode {
            SidebarMode::Items => self.items_ui(ui, sh, actions),
            SidebarMode::Queries => self.queries_ui(ui, sh, actions),
            SidebarMode::History => self.history_ui(ui, sh, actions),
        }
    }

    fn create_menu(&self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        let d = self.cfg.driver.dialect();
        if ui.button("Refresh").clicked() { actions.push(WsAction::RefreshObjects); ui.close(); }
        ui.separator();
        if !matches!(d, Dialect::Redis | Dialect::Elastic) && ui.button("New table…").clicked() { actions.push(WsAction::ShowModal(Box::new(Modal::create_table(self.schema.clone(), d)))); ui.close(); }
        if meta::supports(d, StructureFeature::Databases) && d != Dialect::Redis && ui.button("New database…").clicked() { actions.push(WsAction::ShowModal(Box::new(Modal::NewDatabase { name: String::new(), encoding: String::new() }))); ui.close(); }
        if matches!(d, Dialect::Postgres | Dialect::SqlServer) && ui.button("New schema…").clicked() { actions.push(WsAction::ShowModal(Box::new(Modal::NewSchema { name: String::new() }))); ui.close(); }
        for kind in crate::db::objects::supported(d) {
            if ui.button(format!("New {}…", crate::db::objects::label(kind).to_lowercase())).clicked() {
                actions.push(WsAction::ShowModal(Box::new(Modal::CreateObject(Box::new(crate::db::objects::ObjectDraft::new(kind, self.schema.clone())))))); ui.close();
            }
        }
        if d == Dialect::Sqlite && ui.button("New database file…").clicked() {
            if let Some(path) = rfd::FileDialog::new().add_filter("SQLite database", &["sqlite", "db"]).set_file_name("database.sqlite").save_file() {
                let mut cfg = ConnectionConfig::new(DriverKind::Sqlite); cfg.path = path.display().to_string();
                *sh.create_connection = Some(cfg);
            }
            ui.close();
        }
    }

    /// Tree group header: chevron, name, count. Right-click for create and refresh.
    fn group_header(&self, ui: &mut egui::Ui, id: egui::Id, label: &str, count: &str, open: bool) -> egui::Response {
        let pal = p();
        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), egui::Sense::click());
        let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), super::motion::FAST as f32);
        if h > 0.0 {
            ui.painter().rect_filled(r, egui::CornerRadius::same(8), pal.control().gamma_multiply(h));
        }
        let t = ui.ctx().animate_bool_with_time(id.with("chev"), open, super::motion::SETTLE as f32);
        super::home::paint_chevron(ui.painter(), egui::Rect::from_center_size(egui::pos2(r.left() + 10.0, r.center().y), vec2(12.0, 12.0)), t, pal.text_dim);
        ui.painter().text(egui::pos2(r.left() + 22.0, r.center().y), egui::Align2::LEFT_CENTER, label, medium(12.0), pal.text_dim);
        ui.painter().text(egui::pos2(r.right() - 4.0, r.center().y), egui::Align2::RIGHT_CENTER, count, egui::FontId::monospace(12.0), pal.text_faint);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn items_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        let pal = p();
        let w = ui.available_width();
        let search = super::form::field(ui, &mut self.sidebar_search, "Filter tables", Icon::Filter, w);
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::F)) {
            search.request_focus();
        }
        ui.add_space(12.0);
        if self.init_task.is_some() || self.objects_task.is_some() {
            ui.add(egui::Spinner::new().size(14.0).color(pal.text_dim));
        }
        let q = self.sidebar_search.to_lowercase();
        let active_tab = match self.tabs.get(self.active).map(|t| &t.kind) {
            Some(TabKind::Table(t)) => Some((t.obj.clone(), t.columns.clone(), t.fks.clone())),
            _ => None,
        };
        let active_obj = active_tab.as_ref().map(|a| a.0.clone());
        let dialect = self.cfg.driver.dialect();
        let max_rows = self.stats.values().filter_map(|s| s.rows).max().unwrap_or(0);
        let mut toggle_pin: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let pinned: Vec<DbObject> = self.cfg.pinned.iter().filter_map(|n| self.objects.iter().find(|o| &o.name == n).cloned()).filter(|o| q.is_empty() || fuzzy(&o.name.to_lowercase(), &q)).collect();
            if !pinned.is_empty() {
                let id = egui::Id::unique(("explorer-pinned", self.cfg.id));
                self.group_header(ui, id, "Pinned", &pinned.len().to_string(), true);
                for (idx, obj) in pinned.into_iter().enumerate() {
                    let selected = active_obj.as_ref() == Some(&obj);
                    if let Some(p) = ui.push_id(("pinned", idx), |ui| self.object_row(ui, &obj, selected, true, max_rows, dialect, sh, actions)).inner {
                        toggle_pin = Some(p);
                    }
                }
                ui.add_space(8.0);
            }
            // One section per kind, in first-seen order. `dedup` alone left a second "Views"
            // section when a driver listed kinds interleaved, and the two shared widget ids.
            let mut kinds: Vec<ObjectKind> = Vec::new();
            for o in &self.objects {
                if !kinds.contains(&o.kind) {
                    kinds.push(o.kind);
                }
            }
            for kind in kinds {
                let items: Vec<DbObject> = self.objects.iter().filter(|o| o.kind == kind && (q.is_empty() || fuzzy(&o.name.to_lowercase(), &q))).cloned().collect();
                if items.is_empty() {
                    continue;
                }
                let collapsed = self.collapsed.contains(&kind) && q.is_empty();
                let open_id = egui::Id::unique(("explorer-group", self.cfg.id, kind.section()));
                let section = kind.section();
                let label = sentence_case(section);
                let resp = self.group_header(ui, open_id, &label, &items.len().to_string(), !collapsed);
                if resp.clicked() && !self.collapsed.remove(&kind) {
                    self.collapsed.insert(kind);
                }
                resp.context_menu(|ui| self.create_menu(ui, sh, actions));
                // egui gives every unnamed section body the same scope id, so name it by kind:
                // a view and a function can share a name (pg_stat_statements ships both).
                super::motion::unfold(ui, open_id, !collapsed, |ui| ui.push_id(("section", section), |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (idx, obj) in items.into_iter().enumerate() {
                        let selected = active_obj.as_ref() == Some(&obj);
                        // Indexed scope: a driver may list the same name twice (overloads, duplicates).
                        let pinned = ui.push_id(idx, |ui| self.object_row(ui, &obj, selected, false, max_rows, dialect, sh, actions)).inner;
                        if let Some(p) = pinned {
                            toggle_pin = Some(p);
                        }
                        // Columns unfold only when asked for ("Show columns" in the row menu).
                        // The open table shows keys and types; others show the catalog's names.
                        let expanded = ui.ctx().data(|d| d.get_temp::<bool>(columns_shown_id(self.cfg.id, &obj)).unwrap_or(false));
                        let cols = active_tab.as_ref().filter(|a| a.0 == obj).map(|a| (a.1.clone(), a.2.clone()));
                        let names: &[String] = if cols.is_none() { self.catalog.columns.get(&obj.name).map(|v| v.as_slice()).unwrap_or(&[]) } else { &[] };
                        let open = expanded && (cols.as_ref().map(|c| !c.0.is_empty()).unwrap_or(false) || !names.is_empty());
                        super::motion::unfold(ui, egui::Id::unique(("explorer-cols", self.cfg.id, obj.kind.section(), &obj.schema, &obj.name, &obj.arguments)), open, |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            for n in names {
                                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), egui::Sense::hover());
                                let name = super::home::ellipsize_to(ui.painter(), n, egui::FontId::proportional(12.0), r.right() - 4.0 - (r.left() + 52.0));
                                ui.painter().text(egui::pos2(r.left() + 52.0, r.center().y), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(12.0), pal.text_dim);
                            }
                            if let Some((columns, fks)) = &cols {
                                for c in columns {
                                    let is_fk = fks.iter().any(|f| f.column == c.name);
                                    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), egui::Sense::hover());
                                    let mut x = r.left() + 30.0;
                                    if c.primary_key || is_fk {
                                        let (k, col) = if c.primary_key { ("PK", pk_color()) } else { ("FK", fk_color()) };
                                        ui.painter().text(egui::pos2(x, r.center().y), egui::Align2::LEFT_CENTER, k, super::mono_medium(12.0), col);
                                        x += 22.0;
                                    } else {
                                        x += 22.0;
                                    }
                                    // The name gets the room first; the type takes what is left.
                                    let avail = r.right() - 4.0 - x;
                                    let name_font = egui::FontId::proportional(12.0);
                                    let name_w = ui.painter().layout_no_wrap(c.name.clone(), name_font.clone(), pal.text).size().x;
                                    let ty_room = (avail - name_w.min(avail * 0.6) - 12.0).max(0.0);
                                    let ty = if ty_room < 28.0 { String::new() } else { super::home::ellipsize_to(ui.painter(), &super::short_type(&c.data_type), egui::FontId::monospace(12.0), ty_room) };
                                    let tw = if ty.is_empty() { 0.0 } else { ui.painter().layout_no_wrap(ty.clone(), egui::FontId::monospace(12.0), pal.text_faint).size().x + 12.0 };
                                    let name = super::home::ellipsize_to(ui.painter(), &c.name, name_font, (avail - tw).max(20.0));
                                    ui.painter().text(egui::pos2(x, r.center().y), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(12.0), pal.text_dim);
                                    ui.painter().text(egui::pos2(r.right() - 4.0, r.center().y), egui::Align2::RIGHT_CENTER, ty, egui::FontId::monospace(12.0), pal.text_faint);
                                }
                            }
                        });
                    }
                    ui.add_space(4.0);
                }));
                ui.add_space(4.0);
            }
            if self.objects.is_empty() && self.init_task.is_none() && self.objects_task.is_none() {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| ui.label(faint("No items in this schema")));
            }
        });
        if let Some(name) = toggle_pin {
            if let Some(i) = self.cfg.pinned.iter().position(|n| *n == name) {
                self.cfg.pinned.remove(i);
            } else {
                self.cfg.pinned.push(name);
            }
        }
    }

    /// One explorer row. Returns a table name when its pin was toggled.
    #[allow(clippy::too_many_arguments)]
    fn object_row(&self, ui: &mut egui::Ui, obj: &DbObject, selected: bool, pinned_section: bool, max_rows: u64, dialect: Dialect, sh: &mut Shared, actions: &mut Vec<WsAction>) -> Option<String> {
        let pal = p();
        let _ = max_rows;
        let mut pin = None;
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), egui::Sense::hover());
        let resp = ui.interact(r, ui.scope_id().with(("object-row", obj.kind.section(), &obj.schema, &obj.name, &obj.parent, &obj.arguments, pinned_section)), egui::Sense::click());
        let h = ui.ctx().animate_bool_with_time(resp.id.with("hover"), resp.hovered(), super::motion::FAST as f32);
        if selected {
            ui.painter().rect_filled(r, egui::CornerRadius::same(8), pal.control_on());
        } else if h > 0.0 {
            ui.painter().rect_filled(r, egui::CornerRadius::same(8), pal.control().gamma_multiply(h));
        }
        let icon = match obj.kind {
            ObjectKind::View | ObjectKind::MaterializedView => Icon::View,
            ObjectKind::Function | ObjectKind::Procedure => Icon::Function,
            ObjectKind::Keys => Icon::Key,
            ObjectKind::Sequence => Icon::Layers,
            _ if pinned_section => Icon::Star,
            _ => Icon::Table,
        };
        paint_icon(ui.painter(), egui::Rect::from_center_size(egui::pos2(r.left() + 16.0, r.center().y), vec2(16.0, 16.0)), icon, pal.text_faint);
        let stat = self.stats.get(&obj.name).filter(|_| obj.kind.has_rows()).and_then(|s| s.rows);
        let count = stat.map(short_count).unwrap_or_default();
        let options_rect = egui::Rect::from_min_max(egui::pos2(r.right() - 24.0, r.top()), r.right_bottom());
        let options = ui.interact(options_rect, resp.id.with("options"), egui::Sense::click());
        let show_options = resp.hovered() || options.hovered();
        let right_w = if show_options { 28.0 } else { ui.painter().layout_no_wrap(count.clone(), egui::FontId::monospace(12.0), pal.text).size().x + 12.0 };
        let name = super::home::ellipsize_to(ui.painter(), &obj.display_name(), egui::FontId::proportional(13.0), r.width() - 32.0 - right_w);
        ui.painter().text(egui::pos2(r.left() + 32.0, r.center().y), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(13.0), pal.text);
        if show_options || (selected && count.is_empty()) {
            paint_icon(ui.painter(), options_rect.shrink2(vec2(5.0, 8.0)), Icon::More, if options.hovered() { pal.text } else { pal.text_dim });
        } else if !count.is_empty() {
            ui.painter().text(egui::pos2(r.right() - 4.0, r.center().y), egui::Align2::RIGHT_CENTER, count, egui::FontId::monospace(12.0), pal.text_faint);
        }
        let resp = match self.stats.get(&obj.name).and_then(|s| s.bytes) {
            Some(b) => resp.on_hover_text(format!("{} · {}", obj.name, human_bytes(b))),
            None => resp,
        };
        let cmd = ui.input(|i| i.modifiers.command);
        if resp.double_clicked() {
            actions.push(WsAction::OpenObject { obj: obj.clone(), structure: false, new_tab: true });
        } else if resp.clicked() {
            actions.push(WsAction::OpenObject { obj: obj.clone(), structure: false, new_tab: cmd });
        }
        egui::Popup::menu(&options).frame(table_menu_frame(ui)).style(table_menu_style)
            .show(|ui| self.object_menu(ui, obj, dialect, sh, actions));
        let scripted_id = resp.id.with("scripted-table-menu");
        if obj.kind.has_rows() && ui.ctx().data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("script-open-tablemenu"))).is_some() {
            ui.ctx().data_mut(|d| d.insert_temp(scripted_id, true));
            egui::Popup::open_id(ui.ctx(), egui::Popup::default_response_id(&resp));
        }
        let scripted = ui.ctx().data(|d| d.get_temp::<bool>(scripted_id)).unwrap_or(false);
        let popup = if scripted { egui::Popup::menu(&resp) } else { egui::Popup::context_menu(&resp) };
        popup.frame(table_menu_frame(ui)).style(table_menu_style).show(|ui| {
            if obj.kind.has_rows() {
                let pinned = self.cfg.pinned.contains(&obj.name);
                if ui.button(if pinned { "Unpin" } else { "Pin to top" }).clicked() {
                    pin = Some(obj.name.clone());
                    ui.close();
                }
                ui.separator();
            }
            self.object_menu(ui, obj, dialect, sh, actions);
        });
        pin
    }

    fn object_menu(&self, ui: &mut egui::Ui, obj: &DbObject, d: Dialect, _sh: &mut Shared, actions: &mut Vec<WsAction>) {
        ui.set_min_width(220.0);
        let t = TableRef { schema: obj.schema.clone(), name: obj.name.clone() };
        if obj.kind.has_rows() {
            let id = columns_shown_id(self.cfg.id, obj);
            let shown = ui.ctx().data(|d| d.get_temp::<bool>(id).unwrap_or(false));
            if ui.button(if shown { "Hide columns" } else { "Show columns" }).clicked() {
                ui.ctx().data_mut(|d| d.insert_temp(id, !shown));
                ui.close();
            }
        }
        let mut push = |ui: &mut egui::Ui, label: &str, a: WsAction| {
            if ui.button(label).clicked() {
                actions.push(a);
                ui.close();
            }
        };
        if obj.kind.has_rows() {
            push(ui, "Open in new tab", WsAction::OpenObject { obj: obj.clone(), structure: false, new_tab: true });
            push(ui, "Open structure", WsAction::OpenObject { obj: obj.clone(), structure: true, new_tab: true });
        } else {
            push(ui, "Show definition", WsAction::OpenObject { obj: obj.clone(), structure: true, new_tab: true });
        }
        push(ui, "Open definition in SQL editor", WsAction::OpenDefinitionSql(obj.clone()));
        if ui.button("Copy name").clicked() {
            ui.ctx().copy_text(obj.name.clone());
            ui.close();
        }
        if obj.kind.has_rows() && !matches!(d, Dialect::Redis | Dialect::Mongo) {
            let q = sqlgen::qualified(d, &t);
            let select = if d == Dialect::SqlServer { format!("SELECT TOP 100 * FROM {q};") } else { format!("SELECT * FROM {q} LIMIT 100;") };
            push(ui, "Query in SQL editor", WsAction::OpenQuery { sql: select, title: Some(obj.name.clone()), run: false });
        }
        if obj.kind.has_rows() {
            push(ui, "Export…", WsAction::ExportTable(t.clone(), BrowseRequest { limit: usize::MAX / 4, ..Default::default() }));
        }
        if obj.kind == ObjectKind::Table && !matches!(d, Dialect::Redis | Dialect::Elastic) {
            ui.separator();
            if d != Dialect::Mongo {
                push(ui, "Rename…", WsAction::ShowModal(Box::new(Modal::Rename { obj: obj.clone(), name: obj.name.clone() })));
                push(ui, "Clone table…", WsAction::ShowModal(Box::new(Modal::Clone { obj: obj.clone(), name: format!("{}_copy", obj.name), with_data: false })));
            }
            push(ui, "Truncate…", WsAction::ShowModal(Box::new(Modal::Truncate { obj: obj.clone(), cascade: false, restart: false })));
        }
        let maintenance = crate::db::objects::maintenance(d, obj);
        if !maintenance.is_empty() {
            ui.menu_button("Maintenance", |ui| {
                for (label, sql) in maintenance {
                    push(ui, label, WsAction::ShowModal(Box::new(Modal::Preview { title: label.into(), stmts: vec![sql.clone()], then: Some(Gated::Script { stmts: vec![sql], label: label.into(), refresh: true }) })));
                }
            });
        }
        if obj.kind == ObjectKind::Table {
            ui.menu_button("Add object", |ui| {
                for kind in crate::db::objects::supported(d).into_iter().filter(|k| matches!(k, ObjectKind::Index | ObjectKind::Constraint | ObjectKind::Trigger)) {
                    let mut draft = crate::db::objects::ObjectDraft::new(kind, obj.schema.clone()); draft.table = obj.name.clone();
                    push(ui, crate::db::objects::label(kind), WsAction::ShowModal(Box::new(Modal::CreateObject(Box::new(draft)))));
                }
            });
        }
        if !matches!(obj.kind, ObjectKind::Keys) && !matches!(d, Dialect::Redis | Dialect::Elastic) {
            push(ui, "Drop…", WsAction::ShowModal(Box::new(Modal::Drop { obj: obj.clone(), cascade: false })));
        }
    }

    fn queries_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        let w = ui.available_width();
        super::form::field(ui, &mut self.queries_search, "Search saved queries", Icon::Search, w);
        ui.add_space(12.0);
        let q = self.queries_search.to_lowercase();
        let mut delete = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut any = false;
            for sq in sh.queries.iter().filter(|s| s.connection.map(|c| c == self.cfg.id).unwrap_or(true)).filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q) || s.sql.to_lowercase().contains(&q)) {
                any = true;
                let resp = list_button(ui, &sq.name, &sqlgen::ellipsize(&sq.sql.replace('\n', " "), 80));
                if resp.clicked() {
                    let open_existing = self.tabs.iter().any(|t| matches!(&t.kind, TabKind::Query(qt) if qt.saved_id == Some(sq.id)));
                    if open_existing {
                        actions.push(WsAction::Toast(ToastKind::Info, format!("“{}” is already open", sq.name)));
                    } else {
                        actions.push(WsAction::OpenQuery { sql: sq.sql.clone(), title: Some(sq.name.clone()), run: false });
                    }
                }
                resp.context_menu(|ui| {
                    if ui.button("Open & run").clicked() {
                        actions.push(WsAction::OpenQuery { sql: sq.sql.clone(), title: Some(sq.name.clone()), run: true });
                        ui.close();
                    }
                    if ui.button("Copy SQL").clicked() {
                        ui.ctx().copy_text(sq.sql.clone());
                        ui.close();
                    }
                    if ui.button("Delete").clicked() {
                        delete = Some(sq.id);
                        ui.close();
                    }
                });
            }
            if !any {
                ui.add_space(12.0);
                ui.label(dim("No saved queries. Save one from a query tab with ⌘S."));
            }
        });
        if let Some(id) = delete {
            sh.queries.retain(|q| q.id != id);
            let _ = sh.store.save_queries(sh.queries);
        }
        // Remember queries opened from saved ones.
        if let Some(TabKind::Query(qt)) = self.tabs.last_mut().map(|t| &mut t.kind) {
            if qt.saved_id.is_none() {
                if let Some(sq) = sh.queries.iter().find(|s| s.name == qt.title && s.sql == qt.sql) {
                    qt.saved_id = Some(sq.id);
                }
            }
        }
    }

    fn history_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        if !self.history_loaded {
            self.history = sh.store.load_history(self.cfg.id, sh.settings.history_days);
            self.history_loaded = true;
        }
        let w = ui.available_width();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            super::form::field(ui, &mut self.history_search, "Search history", Icon::Search, w - 36.0);
            if tool_button(ui, Icon::Trash, "Clear history", false).clicked() {
                sh.store.clear_history(self.cfg.id);
                self.history.clear();
            }
        });
        ui.add_space(12.0);
        let q = self.history_search.to_lowercase();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            if self.history.is_empty() {
                ui.label(dim("Queries you run show up here."));
            }
            for e in self.history.iter().rev().filter(|e| q.is_empty() || e.sql.to_lowercase().contains(&q)).take(500) {
                let when = super::home::relative_time(e.at);
                let status = if e.ok { format!("{} ms · {} · {when}", e.elapsed_ms, e.database) } else { format!("failed · {when}") };
                let resp = list_button(ui, &sqlgen::ellipsize(&e.sql.replace('\n', " "), 80), &status);
                if resp.double_clicked() {
                    actions.push(WsAction::OpenQuery { sql: e.sql.clone(), title: None, run: false });
                }
                let resp = resp.on_hover_text(&e.sql);
                resp.context_menu(|ui| {
                    if ui.button("Open in new tab").clicked() {
                        actions.push(WsAction::OpenQuery { sql: e.sql.clone(), title: None, run: false });
                        ui.close();
                    }
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(e.sql.clone());
                        ui.close();
                    }
                });
            }
        });
    }

    fn tab_bar_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        let pal = p();
        let mut close = None;
        let strip = ui.max_rect();
        ui.painter().hline(strip.x_range(), strip.top() + 39.5, egui::Stroke::new(1.0, line()));
        egui::ScrollArea::horizontal().id_salt(("tabs", self.cfg.id)).scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let strip_left = ui.min_rect().left();
                let ink_slot = ui.painter().add(egui::Shape::Noop);
                let mut ink: Option<egui::Rect> = None;
                for (i, tab) in self.tabs.iter().enumerate() {
                    let selected = i == self.active;
                    let title = tab.title();
                    let italic = matches!(&tab.kind, TabKind::Table(t) if t.preview);
                    let pending = match &tab.kind {
                        TabKind::Table(t) => t.pending.count() + t.structure_changes().len(),
                        _ => 0,
                    };
                    // Fixed 172 px tabs, like the design; the title is cut to fit.
                    let (r, resp) = ui.allocate_exact_size(vec2(172.0, 40.0), egui::Sense::click());
                    let h = ui.ctx().animate_bool_with_time(resp.id.with("hover"), resp.hovered(), super::motion::FAST as f32);
                    if h > 0.0 && !selected {
                        ui.painter().rect_filled(r.shrink2(vec2(2.0, 5.0)), egui::CornerRadius::same(255), pal.control().gamma_multiply(h));
                    }
                    if selected {
                        ink = Some(r);
                    }
                    let fg = if selected { pal.text } else { mix(pal.text_dim, pal.text, h) };
                    paint_icon(ui.painter(), egui::Rect::from_center_size(egui::pos2(r.left() + 20.0, r.center().y), vec2(16.0, 16.0)), tab.icon(), fg);
                    let badge_w = if pending > 0 { 22.0 } else { 0.0 };
                    let room = r.width() - 36.0 - 28.0 - badge_w;
                    let shown = super::home::ellipsize_to(ui.painter(), &title, medium(13.0), room);
                    let mut job = egui::text::LayoutJob::simple_singleline(shown, medium(13.0), fg);
                    if italic {
                        job.sections[0].format.italics = true;
                    }
                    let galley = ui.painter().layout_job(job);
                    let tx = r.left() + 36.0;
                    let gw = galley.size().x;
                    ui.painter().galley(egui::pos2(tx, r.center().y - galley.size().y / 2.0), galley, fg);
                    if pending > 0 {
                        ui.painter().text(egui::pos2(tx + gw + 8.0, r.center().y), egui::Align2::LEFT_CENTER, pending.to_string(), egui::FontId::monospace(12.0), pal.accent);
                    }
                    let cr = egui::Rect::from_center_size(egui::pos2(r.right() - 18.0, r.center().y), vec2(20.0, 20.0));
                    let hover_close = ui.rect_contains_pointer(cr);
                    if tab.dirty() && !hover_close && pending == 0 && !resp.hovered() {
                        ui.painter().circle_filled(cr.center(), 3.0, pal.text_dim);
                    } else if resp.hovered() {
                        if hover_close {
                            ui.painter().rect_filled(cr, egui::CornerRadius::same(255), pal.control_hover());
                        }
                        paint_icon(ui.painter(), cr.shrink(5.0), Icon::Close, if hover_close { pal.text } else { pal.text_dim });
                    }
                    let tooltip = match &tab.kind {
                        TabKind::Query(q) => q.file_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| title.clone()),
                        _ => title.clone(),
                    };
                    let resp = resp.on_hover_text(&tooltip);
                    if resp.clicked() {
                        if hover_close {
                            close = Some(i);
                        } else {
                            self.active = i;
                        }
                    }
                    if resp.middle_clicked() {
                        close = Some(i);
                    }
                    resp.context_menu(|ui| {
                        if let TabKind::Table(table) = &tab.kind {
                            self.object_menu(ui, &table.obj, self.cfg.driver.dialect(), sh, actions);
                            ui.separator();
                        } else if let TabKind::Query(q) = &tab.kind {
                            if ui.button("Save to SQL file…").clicked() {
                                actions.push(WsAction::SaveQueryAsFile(tab.id));
                                ui.close();
                            }
                            if q.file_path.is_some() && ui.button("Reload from disk").clicked() {
                                actions.push(WsAction::ReloadSqlFile(tab.id));
                                ui.close();
                            }
                            ui.separator();
                        }
                        if ui.button("Close tab").clicked() {
                            close = Some(i);
                            ui.close();
                        }
                        if ui.button("Close other tabs").clicked() {
                            close = Some(usize::MAX - i);
                            ui.close();
                        }
                    });
                }
                // The selected tab's pill slides to it instead of jumping. Painted behind the labels.
                if let Some(t) = ink {
                    let id = egui::Id::unique(("tab-ink", self.cfg.id));
                    let x = super::motion::glide(ui.ctx(), id.with("x"), t.left() - strip_left, super::motion::SETTLE);
                    let pill = egui::Rect::from_min_size(egui::pos2(strip_left + x, t.top()), t.size()).shrink2(vec2(2.0, 5.0));
                    ui.painter().set(ink_slot, egui::Shape::rect_filled(pill, egui::CornerRadius::same(255), pal.control_on()));
                }
                ui.add_space(4.0);
                ui.allocate_ui_with_layout(vec2(36.0, 40.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if tool_button(ui, Icon::Plus, "New query (⌘T)", false).clicked() {
                        actions.push(WsAction::OpenQuery { sql: String::new(), title: None, run: false });
                    }
                });
            });
        });
        // Pin a preview tab once its data is edited.
        if let Some(Tab { kind: TabKind::Table(t), .. }) = self.tabs.get_mut(self.active) {
            if t.has_changes() {
                t.preview = false;
            }
        }
        if let Some(i) = close {
            if i > self.tabs.len() {
                let keep = usize::MAX - i;
                let id = self.tabs[keep].id;
                if !self.defer_transaction_action(TransactionAction::CloseOthers(id)) {
                    self.tabs.retain(|tab| tab.id == id);
                    self.active = 0;
                }
            } else {
                self.close_tab(i);
            }
        }
    }

    fn right_ui(&mut self, ui: &mut egui::Ui, sh: &mut Shared, session: &Arc<Session>, actions: &mut Vec<WsAction>) {
        let ctx = ui.ctx().clone();
        match self.right {
            RightPanel::RowDetail => {
                if let Some(Tab { kind: TabKind::Table(t), .. }) = self.tabs.get_mut(self.active) {
                    let mut cx = TabCtx { ctx: &ctx, session, settings: sh.settings, store: sh.store, actions };
                    t.row_detail_ui(ui, &mut cx);
                } else {
                    empty_state(ui, Icon::Rows, "Nothing to inspect", "Open a table and select a row");
                }
            }
            RightPanel::Assistant => {
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), egui::Sense::hover());
                    paint_icon(ui.painter(), r, Icon::Sparkle, p().accent);
                    ui.label(title("Assistant", 15.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button(ui, Icon::Close, "Close").clicked() {
                            self.right = RightPanel::None;
                        }
                    });
                });
                ui.add_space(8.0);
                let mut cx = TabCtx { ctx: &ctx, session, settings: sh.settings, store: sh.store, actions };
                let catalog = self.catalog.clone();
                self.assistant.ui(ui, &mut cx, &catalog, sh.store);
            }
            RightPanel::None => {}
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context, sh: &mut Shared, actions: &mut Vec<WsAction>) {
        use egui::{Key, Modifiers};
        let cmd = Modifiers::COMMAND;
        let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        let typing = ctx.memory(|m| m.focused().is_some());
        if ctx.input_mut(|i| i.consume_key(cmd, Key::T)) {
            actions.push(WsAction::OpenQuery { sql: String::new(), title: None, run: false });
        }
        if ctx.input_mut(|i| i.consume_key(cmd, Key::E)) {
            actions.push(WsAction::OpenQuery { sql: String::new(), title: None, run: false });
        }
        if ctx.input_mut(|i| i.consume_key(cmd, Key::O)) {
            actions.push(WsAction::OpenSqlFile);
        }
        if ctx.input_mut(|i| i.consume_key(cmd, Key::W)) && !self.tabs.is_empty() {
            self.close_tab(self.active);
        }
        if ctx.input_mut(|i| i.consume_key(cmd, Key::P)) {
            self.modal = Some(Modal::open_anything());
        }
        if ctx.input_mut(|i| i.consume_key(cmd, Key::K)) && !self.databases.is_empty() {
            self.modal = Some(Modal::SwitchDatabase { query: String::new(), selected: 0 });
        }
        if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::C)) {
            self.console = !self.console;
        }
        if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::R)) {
            self.reconnect(ctx);
            sh.toasts.info("Reconnecting…");
        }
        if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::OpenBracket)) && self.active > 0 {
            self.active -= 1;
        }
        if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::CloseBracket)) && self.active + 1 < self.tabs.len() {
            self.active += 1;
        }
        if ctx.input_mut(|i| i.consume_key(cmd, Key::Period)) {
            self.cancel_active_query();
        }
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let id = tab.id;
        match &mut tab.kind {
            TabKind::Table(t) => {
                if ctx.input_mut(|i| i.consume_key(cmd, Key::S)) {
                    actions.push(WsAction::RequestCommit(id));
                }
                if ctx.input_mut(|i| i.consume_key(cmd, Key::R)) {
                    actions.push(WsAction::RefreshObjects);
                    if let Some(s) = self.session.clone() {
                        let mut acts = Vec::new();
                        let cx = TabCtx { ctx, session: &s, settings: sh.settings, store: sh.store, actions: &mut acts };
                        t.reload(&cx);
                    }
                }
                if ctx.input_mut(|i| i.consume_key(cmd, Key::F)) {
                    t.toggle_filters();
                }
                if ctx.input_mut(|i| i.consume_key(cmd, Key::Num1)) {
                    t.view = TableView::Data;
                }
                if ctx.input_mut(|i| i.consume_key(cmd, Key::Num2)) {
                    t.view = TableView::Structure;
                }
                let editable = t.editable(self.cfg.read_only);
                if !typing && editable && ctx.input_mut(|i| i.consume_key(cmd, Key::I)) {
                    t.insert_row();
                }
                if !typing && editable && ctx.input_mut(|i| i.consume_key(cmd, Key::D)) {
                    t.duplicate_rows();
                }
            }
            TabKind::Query(_) => {
                // Check Cmd+Shift+S before Cmd+S so Shift isn't swallowed.
                if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::S)) {
                    actions.push(WsAction::SaveQueryAsFile(id));
                } else if ctx.input_mut(|i| i.consume_key(cmd, Key::S)) {
                    actions.push(WsAction::SaveQuery(id));
                }
            }
            _ => {}
        }
    }
}

/// The STRATA_SCRIPT steps, handed to the first workspace only.
fn take_script() -> std::collections::VecDeque<String> {
    static TAKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if TAKEN.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Default::default();
    }
    if !cfg!(debug_assertions) { return Default::default(); }
    std::env::var("STRATA_SCRIPT").map(|s| s.split(';').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default()
}

/// Subsequence match: "usr" matches "users".
/// "PostgreSQL 16.4" from a driver label and a server banner such as
/// "PostgreSQL 16.4 (Debian 16.4-1) on x86_64…" or "3.54.1".
fn short_version(label: &str, banner: &str) -> String {
    match banner.split_whitespace().find(|w| w.starts_with(|c: char| c.is_ascii_digit())) {
        Some(v) => format!("{label} {}", v.trim_end_matches([',', ';'])),
        None => label.to_string(),
    }
}

pub fn fuzzy(hay: &str, needle: &str) -> bool {
    if hay.contains(needle) {
        return true;
    }
    let mut it = hay.chars();
    needle.chars().all(|c| it.any(|h| h == c))
}

fn console_ui(ui: &mut egui::Ui, session: &Arc<Session>) {
    let pal = p();
    ui.horizontal(|ui| {
        section_label(ui, "Console");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("Clear").clicked() {
                if let Ok(mut l) = session.log.lock() {
                    l.clear();
                }
            }
        });
    });
    egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
        if let Ok(lines) = session.log.lock() {
            for l in lines.iter() {
                ui.horizontal_top(|ui| {
                    ui.label(RichText::new(l.at.format("%H:%M:%S").to_string()).monospace().size(11.0).color(pal.text_faint));
                    ui.add(egui::Label::new(RichText::new(&l.text).monospace().size(11.5).color(if l.ok { pal.text_dim } else { pal.danger })).wrap());
                });
            }
        }
    });
}

fn admin_ui(a: &mut AdminTab, ui: &mut egui::Ui, cx: &mut TabCtx) {
    let pal = p();
    if a.task.is_none() && (a.data.columns.is_empty() && a.error.is_none() || (a.auto_refresh && a.last.elapsed().as_secs() >= 3)) {
        let kind = a.kind;
        a.last = Instant::now();
        a.task = Some(cx.session.spawn(cx.ctx, move |d| async move {
            let mut d = d.lock().await;
            if kind == AdminKind::Processes { d.processes().await } else { d.users().await }
        }));
    }
    if let Some(r) = take(&mut a.task) {
        match r {
            Ok(res) => {
                a.rows = res.rows.clone();
                a.data = res;
                a.error = None;
            }
            Err(e) => a.error = Some(format!("{e:#}")),
        }
    }
    if a.auto_refresh {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
    }
    egui::Frame::new().fill(pal.content).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(if a.kind == AdminKind::Processes { "Process list" } else { "Users & roles" }).strong());
            if icon_button(ui, Icon::Refresh, "Refresh").clicked() {
                a.data.columns.clear();
                a.error = None;
            }
            if a.task.is_some() {
                ui.add(egui::Spinner::new().size(13.0));
            }
            if a.kind == AdminKind::Processes {
                ui.checkbox(&mut a.auto_refresh, "Auto refresh");
                let sel = a.grid.cursor.map(|(r, _)| r);
                if let Some(r) = sel {
                    let pid = a.rows.get(r).and_then(|row| row.first().cloned().flatten());
                    if let Some(pid) = pid {
                        if danger_button(ui, &format!("Kill {pid}")).clicked() {
                            cx.actions.push(WsAction::ShowModal(Box::new(Modal::ConfirmAction { title: format!("Kill process {pid}?"), body: "The session's running statement is cancelled and its connection closed.".into(), action: WsAction::KillProcess(pid), danger: true })));
                        }
                    }
                }
            } else {
                let d = cx.session.dialect();
                if ui.button("+ New user").clicked() {
                    cx.actions.push(WsAction::ShowModal(Box::new(Modal::CreateUser { name: String::new(), password: String::new(), dialect: d })));
                }
                if let Some((r, _)) = a.grid.cursor {
                    if let Some(name) = a.rows.get(r).and_then(|row| row.first().cloned().flatten()) {
                        let host = a.data.col("host").and_then(|c| a.rows.get(r).and_then(|row| row.get(c).cloned().flatten()));
                        if danger_button(ui, &format!("Drop {name}")).clicked() {
                            let stmt = dialogs::drop_user_sql(d, &name, host.as_deref());
                            cx.actions.push(WsAction::ShowModal(Box::new(Modal::ConfirmAction { title: format!("Drop user {name}?"), body: stmt.clone(), action: WsAction::RunScript { stmts: vec![stmt], label: format!("Dropped {name}"), refresh: false }, danger: true })));
                        }
                    }
                }
            }
        });
    });
    if let Some(e) = &a.error {
        ui.label(RichText::new(e).color(pal.danger));
        return;
    }
    let opts = grid::GridOptions { id: egui::Id::unique(("admin", a.id)), editable: false, null_text: "NULL", font_size: cx.settings.grid_font_size, row_height: None, show_row_numbers: cx.settings.show_row_numbers, alternating_rows: cx.settings.alternating_rows };
    let src = ResultSource { meta: grid::result_meta(&a.data), rows: &a.rows, sort: &[] };
    for ev in grid::show(ui, &src, &mut a.grid, &opts) {
        if let grid::GridEvent::CopyCells = ev {
            if let Some((r, c)) = a.grid.cursor {
                cx.ctx.copy_text(a.rows.get(r).and_then(|row| row.get(c).cloned().flatten()).unwrap_or_default());
            }
        }
    }
}

// The egui context for code paths (gated execution) that run outside a `ui` call.
thread_local! {
    static SH_CTX: std::cell::RefCell<Option<egui::Context>> = const { std::cell::RefCell::new(None) };
}

fn set_sh_ctx(ctx: &egui::Context) {
    SH_CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));
}

fn sh_ctx() -> egui::Context {
    SH_CTX.with(|c| c.borrow().clone()).unwrap_or_default()
}


/// Sidebar list row: a title and a small mono line under it.
fn list_button(ui: &mut egui::Ui, title: &str, small: &str) -> egui::Response {
    let pal = p();
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), egui::Sense::click());
    let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), super::motion::FAST as f32);
    if h > 0.0 {
        ui.painter().rect_filled(r, egui::CornerRadius::same(4), pal.surface.gamma_multiply(h));
    }
    let w = r.width() - 16.0;
    let t = super::home::ellipsize_to(ui.painter(), title, egui::FontId::proportional(13.0), w);
    ui.painter().text(egui::pos2(r.left() + 8.0, r.top() + 6.0), egui::Align2::LEFT_TOP, t, egui::FontId::proportional(13.0), pal.text);
    let s = super::home::ellipsize_to(ui.painter(), small, egui::FontId::monospace(12.0), w);
    ui.painter().text(egui::pos2(r.left() + 8.0, r.top() + 26.0), egui::Align2::LEFT_TOP, s, egui::FontId::monospace(12.0), pal.text_faint);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// "TABLES" or "tables" → "Tables".
fn sentence_case(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut c = lower.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Whether the sidebar shows a table's columns, kept per connection, schema and table.
fn columns_shown_id(conn: uuid::Uuid, obj: &DbObject) -> egui::Id {
    egui::Id::unique(("explorer-columns-shown", conn, &obj.schema, &obj.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CompletionDriver(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    #[async_trait::async_trait]
    impl Driver for CompletionDriver {
        fn kind(&self) -> DriverKind { DriverKind::SqlServer }
        fn current_database(&self) -> String { "ATMBersama".into() }
        async fn switch_database(&mut self, _: &str) -> anyhow::Result<()> { panic!("completion must not switch databases") }
        async fn execute(&mut self, sql: &str) -> anyhow::Result<Vec<QueryResult>> {
            self.0.lock().unwrap().push(sql.to_string());
            assert!(sql.starts_with("SELECT s.name, o.name, c.name FROM "));
            if sql.contains("[DeniedDb]") { anyhow::bail!("database access denied"); }
            Ok(vec![QueryResult { rows: vec![vec![Some("dbo".into()), Some("AJ_123".into()), Some("id".into())]], ..Default::default() }])
        }
    }

    #[tokio::test]
    async fn completion_metadata_is_cached_and_never_switches_database_or_retries_denials() {
        let ctx = egui::Context::default();
        let mut cfg = ConnectionConfig::new(DriverKind::Sqlite); cfg.path = ":memory:".into();
        let mut workspace = Workspace::open(cfg.clone(), &ctx);
        workspace.connecting = None;
        let mut session = Session::open(cfg).await.unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        session.driver = Arc::new(tokio::sync::Mutex::new(Box::new(CompletionDriver(queries.clone()))));
        session.cfg.driver = DriverKind::SqlServer;
        workspace.session = Some(Arc::new(session));
        workspace.cfg.driver = DriverKind::SqlServer;
        workspace.context_ready = true;
        workspace.current_db = "ATMBersama".into();
        workspace.schema = "dbo".into();
        workspace.databases = vec!["ATMBersama".into(), "OtherDb".into(), "DeniedDb".into()];
        workspace.latency_ms = Some(0);
        let store = Store::for_test(std::env::temp_dir().join(format!("strata-completion-{}", uuid::Uuid::new_v4())));
        let settings = Settings::default();
        let mut toasts = Toasts::default();
        let mut sh = Shared {
            store: &store, settings: &settings, queries: &mut Vec::new(), boards: &mut Vec::new(), toasts: &mut toasts,
            edit_connection: &mut None, workspace_choices: &[], switch_workspace: &mut None, show_home: &mut false,
            open_settings: &mut false, workspace_command: &mut None, create_connection: &mut None, app_request: &mut None,
        };
        workspace.handle(WsAction::LoadCompletionCatalog("UnknownDb".into()), &mut sh, &ctx);
        assert!(workspace.completion_task.is_none(), "only known database names may be queried");
        for database in ["OtherDb", "DeniedDb"] {
            workspace.handle(WsAction::LoadCompletionCatalog(database.into()), &mut sh, &ctx);
            workspace.handle(WsAction::LoadCompletionCatalog(database.into()), &mut sh, &ctx);
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while workspace.completion_task.is_some() && Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                workspace.poll(&ctx, &mut sh);
            }
            assert!(workspace.completion_task.is_none(), "metadata task must finish");
            workspace.handle(WsAction::LoadCompletionCatalog(database.into()), &mut sh, &ctx);
            assert!(workspace.completion_task.is_none(), "cached success or failure must not query again on idle frames");
        }
        assert_eq!(queries.lock().unwrap().len(), 2);
        assert!(workspace.catalog.namespaces.contains_key(&vec!["otherdb".into(), "dbo".into(), "aj_123".into()]));
        assert!(workspace.catalog.failed_databases.contains("denieddb"));
        assert_eq!(workspace.current_db, "ATMBersama");
        assert_eq!(workspace.schema, "dbo");
    }

    #[test]
    fn short_type_shortens_long_postgres_spellings_and_keeps_others() {
        assert_eq!(super::super::short_type("character varying(255)"), "varchar(255)");
        assert_eq!(super::super::short_type("timestamp without time zone"), "timestamp");
        assert_eq!(super::super::short_type("timestamp with time zone"), "timestamptz");
        assert_eq!(super::super::short_type("character(2)"), "char(2)");
        assert_eq!(super::super::short_type("INTEGER"), "integer");
        assert_eq!(super::super::short_type("jsonb"), "jsonb");
    }

    #[tokio::test]
    async fn navigation_and_closure_preserve_pending_query_work() {
        let ctx = egui::Context::default();
        let mut cfg = ConnectionConfig::new(DriverKind::Sqlite);
        cfg.path = std::env::temp_dir().join(format!("strata-navigation-{}.sqlite", uuid::Uuid::new_v4())).display().to_string();
        let mut workspace = Workspace::open(cfg.clone(), &ctx);
        workspace.connecting = None;
        let session = Arc::new(Session::open(cfg.clone()).await.unwrap());
        workspace.session = Some(session.clone());
        workspace.current_db = "original".into();
        let store = Store::for_test(std::env::temp_dir().join(format!("strata-navigation-store-{}", uuid::Uuid::new_v4())));
        let settings = Settings::default();
        let id = workspace.open_query("SELECT 1".into(), None);
        let mut actions = Vec::new();
        let mut cx = TabCtx { ctx: &ctx, session: &session, settings: &settings, store: &store, actions: &mut actions };
        let TabKind::Query(q) = &mut workspace.tabs[0].kind else { panic!("query tab") };
        q.start("SELECT 1".into(), &cx, cfg, "main".into());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while q.is_running() && std::time::Instant::now() < deadline { tokio::time::sleep(std::time::Duration::from_millis(5)).await; q.poll(&mut cx); }
        assert!(q.has_pending_transaction());
        assert!(!q.is_running());
        workspace.close_tab(0);
        assert_eq!(workspace.tabs.len(), 1);
        assert!(workspace.transaction_action == Some(TransactionAction::CloseTab(id)));
        let mut queries = Vec::new(); let mut boards = Vec::new(); let mut toasts = Toasts::default(); let mut edit = None;
        let mut switch = None; let mut home = false; let mut settings_open = false; let mut command = None; let mut create = None; let mut app_request = None;
        let mut sh = Shared { store: &store, settings: &settings, queries: &mut queries, boards: &mut boards, toasts: &mut toasts, edit_connection: &mut edit, workspace_choices: &[], switch_workspace: &mut switch, show_home: &mut home, open_settings: &mut settings_open, workspace_command: &mut command, create_connection: &mut create, app_request: &mut app_request };
        let mut initial = ctx.run_ui(egui::RawInput::default(), |_ui| workspace.transaction_dialog(&ctx, &mut sh));
        initial.textures_delta.clear();
        let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let mut output = ctx.run_ui(egui::RawInput { events: vec![escape], ..Default::default() }, |_ui| workspace.transaction_dialog(&ctx, &mut sh));
        output.textures_delta.clear();
        assert!(workspace.transaction_action.is_none(), "Escape cancels the close request");
        assert!(workspace.has_pending_transactions());
        workspace.handle(WsAction::SwitchDatabase("other".into()), &mut sh, &ctx);
        assert_eq!(workspace.current_db, "original");
        assert!(workspace.transaction_action == Some(TransactionAction::Database("other".into())));
        workspace.transaction_action = None;
        workspace.handle(WsAction::SetAutoCommit { tab: id, enabled: true }, &mut sh, &ctx);
        assert!(matches!(&workspace.tabs[0].kind, TabKind::Query(q) if !q.auto_commit));
        assert!(workspace.transaction_action == Some(TransactionAction::AutoCommit(id, true)));
        workspace.transaction_action = None;
        workspace.reconnect(&ctx);
        assert!(workspace.transaction_action == Some(TransactionAction::Reconnect));
        workspace.transaction_action = None;
        workspace.close_tab(0);
        let TabKind::Query(q) = &mut workspace.tabs[0].kind else { panic!("query tab") };
        q.finish_transaction(&ctx, false);
        while q.transaction_busy() && std::time::Instant::now() < deadline { tokio::time::sleep(std::time::Duration::from_millis(5)).await; q.poll_transaction(); }
        assert!(!q.has_pending_transaction());
        workspace.transaction_dialog(&ctx, &mut sh);
        assert!(workspace.tabs.is_empty(), "close continues only after successful resolution");
        let id = workspace.open_query("SELECT 1".into(), None);
        workspace.context_ready = false;
        workspace.handle(WsAction::RunQuery { tab_id: id, sql: "SELECT 1".into() }, &mut sh, &ctx);
        workspace.run_gated(Gated::Query { tab: id, sql: "SELECT 1".into() }, &mut sh);
        assert!(matches!(&workspace.tabs[0].kind, TabKind::Query(q) if !q.is_running() && !q.has_pending_transaction()), "neither Run nor a delayed approval may execute during a database transition");
    }

    #[test]
    fn selected_table_has_context_menu_and_options_button() {
        let ctx = egui::Context::default();
        let mut cfg = ConnectionConfig::new(DriverKind::Sqlite); cfg.path = ":memory:".into();
        let mut workspace = Workspace::open(cfg, &ctx);
        workspace.connecting = None;
        let store = Store::for_test(std::env::temp_dir().join("strata-menu-test"));
        let settings = Settings::default();
        let object = DbObject { schema: "main".into(), name: "orders".into(), kind: ObjectKind::Table, parent: None, arguments: None };
        let frame = |events, time| {
            let mut queries = Vec::new(); let mut boards = Vec::new(); let mut toasts = Toasts::default(); let mut edit = None;
            let mut switch = None; let mut home = false; let mut settings_open = false; let mut command = None; let mut create = None;
            let mut shared = Shared { store: &store, settings: &settings, queries: &mut queries, boards: &mut boards, toasts: &mut toasts, edit_connection: &mut edit, workspace_choices: &[], switch_workspace: &mut switch, show_home: &mut home, open_settings: &mut settings_open, workspace_command: &mut command, create_connection: &mut create, app_request: &mut None };
            let mut actions = Vec::new(); let mut row_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(600.0,900.0))), events, time: Some(time), ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let id = ui.scope_id().with(("object-row", object.kind.section(), &object.schema, &object.name, &object.parent, &object.arguments, false));
                    workspace.object_row(ui, &object, true, false, 0, Dialect::Sqlite, &mut shared, &mut actions);
                    row_rect = ctx.read_response(id).expect("object row rendered").rect;
                });
            });
            fn text(shape: &egui::epaint::Shape, all: &mut Vec<String>) {
                match shape { egui::epaint::Shape::Text(shape) => all.push(shape.galley.text().to_string()), egui::epaint::Shape::Vec(shapes) => for shape in shapes { text(shape,all); }, _ => {} }
            }
            let mut labels = Vec::new(); for shape in &output.shapes { text(&shape.shape, &mut labels); }
            output.textures_delta.clear();
            (row_rect, labels)
        };
        frame(Vec::new(), 0.0);
        let (rect, _) = frame(Vec::new(), 0.01);
        let point = egui::pos2(rect.left()+60.0, rect.center().y);
        let button = |pos, button, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE };
        frame(vec![egui::Event::PointerMoved(point), button(point, egui::PointerButton::Secondary, true)], 0.1);
        frame(vec![button(point, egui::PointerButton::Secondary, false)], 0.12);
        let (_, labels) = frame(Vec::new(), 0.14);
        assert!(labels.iter().any(|label| label == "Open structure"), "right-click menu: {labels:?}");
        assert!(labels.iter().any(|label| label == "Drop…"), "right-click must expose object operations");
        frame(vec![egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }], 0.2);
        let point = egui::pos2(rect.right()-12.0, rect.center().y);
        frame(vec![egui::Event::PointerMoved(point), button(point, egui::PointerButton::Primary, true)], 0.3);
        frame(vec![button(point, egui::PointerButton::Primary, false)], 0.32);
        let (_, labels) = frame(Vec::new(), 0.34);
        assert!(labels.iter().any(|label| label == "Open structure"), "options-button menu: {labels:?}");
    }

    #[test]
    fn env_bar_version_keeps_the_number_and_drops_the_build_banner() {
        assert_eq!(short_version("PostgreSQL", "PostgreSQL 16.4 (Debian 16.4-1.pgdg120+2) on x86_64-pc-linux-gnu"), "PostgreSQL 16.4");
        assert_eq!(short_version("SQLite", "3.54.1"), "SQLite 3.54.1");
        assert_eq!(short_version("Redis", "unknown"), "Redis");
    }

    #[test]
    fn fuzzy_matches_subsequences() {
        assert!(fuzzy("user_accounts", "usac"));
        assert!(fuzzy("orders", "ord"));
        assert!(!fuzzy("orders", "xyz"));
    }

    #[test]
    fn local_sql_file_open_save_reload_dedupe_and_blank_tab_reuse() {
        let dir = std::env::temp_dir().join(format!("strata-sql-ws-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path_a = dir.join("orders.sql");
        let path_b = dir.join("users.sql");
        std::fs::write(&path_a, "SELECT 1;\r\nSELECT 2;\r\n").unwrap();
        std::fs::write(&path_b, "SELECT 3;\n").unwrap();

        let ctx = egui::Context::default();
        let mut cfg = ConnectionConfig::new(DriverKind::Sqlite);
        cfg.path = ":memory:".into();
        let mut ws = Workspace::open(cfg, &ctx);
        ws.connecting = None;
        let store = Store::for_test(dir.join("store"));
        let settings = Settings::default();
        let mut queries = Vec::new();
        let mut boards = Vec::new();
        let mut toasts = Toasts::default();
        let mut edit = None;
        let mut switch = None;
        let mut home = false;
        let mut settings_open = false;
        let mut command = None;
        let mut create = None;
        let mut app_request = None;
        let mut sh = Shared {
            store: &store, settings: &settings, queries: &mut queries, boards: &mut boards, toasts: &mut toasts,
            edit_connection: &mut edit, workspace_choices: &[], switch_workspace: &mut switch, show_home: &mut home,
            open_settings: &mut settings_open, workspace_command: &mut command, create_connection: &mut create, app_request: &mut app_request,
        };

        let scratch_id = ws.open_query(String::new(), None);
        assert_eq!(ws.tabs.len(), 1);
        ws.handle(WsAction::OpenSqlFilePath(path_a.clone()), &mut sh, &ctx);
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].id, scratch_id);
        let TabKind::Query(q) = &ws.tabs[0].kind else { panic!("expected query tab") };
        assert_eq!(q.title, "orders.sql");
        assert_eq!(q.file_path.as_deref(), Some(path_a.as_path()));
        assert_eq!(q.sql, "SELECT 1;\nSELECT 2;\n");
        assert!(!q.dirty);
        assert!(!ws.tabs[0].dirty());

        if let TabKind::Query(q) = &mut ws.tabs[0].kind {
            q.sql.push_str("SELECT 4;\n");
            q.dirty = true;
        }
        assert!(ws.tabs[0].dirty());
        ws.handle(WsAction::SaveQuery(scratch_id), &mut sh, &ctx);
        assert!(!ws.tabs[0].dirty());
        assert!(ws.modal.is_none(), "file-backed Save must not open the Saved Queries modal");
        assert_eq!(std::fs::read_to_string(&path_a).unwrap(), "SELECT 1;\nSELECT 2;\nSELECT 4;\n");

        ws.handle(WsAction::OpenSqlFilePath(path_b.clone()), &mut sh, &ctx);
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.active, 1);
        assert_eq!(ws.tabs[1].title(), "users.sql");

        ws.handle(WsAction::OpenSqlFilePath(path_a.clone()), &mut sh, &ctx);
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.active, 0);

        std::fs::write(&path_a, "SELECT 99;\n").unwrap();
        if let TabKind::Query(q) = &mut ws.tabs[0].kind {
            q.dirty = true;
        }
        ws.handle(WsAction::ReloadSqlFile(scratch_id), &mut sh, &ctx);
        let TabKind::Query(q) = &ws.tabs[0].kind else { panic!("expected query tab") };
        assert_eq!(q.sql, "SELECT 99;\n");
        assert!(!q.dirty);

        ws.handle(WsAction::OpenSqlInEditor { path: None, sql: "SELECT 'dump';".into() }, &mut sh, &ctx);
        assert_eq!(ws.tabs.len(), 3);
        assert_eq!(ws.active, 2);
        let TabKind::Query(q) = &ws.tabs[2].kind else { panic!("expected query tab") };
        assert!(q.file_path.is_none());
        assert_eq!(q.sql, "SELECT 'dump';");

        let _ = std::fs::remove_dir_all(dir);
    }
}
