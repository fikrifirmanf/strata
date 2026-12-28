//! SQL query tab: the editor on top, then one result card per statement (table, chart or plan).

use super::editor::{Catalog, SqlEditor};
use super::grid::{self, GridEvent, GridState, ResultSource};
use super::workspace::{TabCtx, WsAction};
use super::{dim, faint, p, paint_icon, Icon, ToastKind};
use crate::db::QueryResult;
use crate::model::Dialect;
use crate::model::ConnectionConfig;
use crate::query_transaction::{self, ManagedQuery, TransactionState};
use crate::runtime::{take, Task};
use egui::{vec2, Color32, CornerRadius, RichText, Stroke, Ui};

#[derive(Clone)]
enum PageConnection {
    Managed(ManagedQuery),
    Shared(std::sync::Arc<crate::runtime::Session>),
}

impl PageConnection {
    async fn run(&self, sql: &str, timeout: u64, page_size: usize) -> anyhow::Result<LoadedResults> {
        let results = match self {
            Self::Managed(query) => query.execute_paged(sql, timeout, page_size).await?,
            Self::Shared(session) => {
                let mut driver = session.driver.lock().await;
                if timeout > 0 {
                    tokio::time::timeout(std::time::Duration::from_secs(timeout), driver.execute_paged(sql, page_size))
                        .await.map_err(|_| anyhow::anyhow!("Query timed out after {timeout} seconds"))??
                } else { driver.execute_paged(sql, page_size).await? }
            }
        };
        Ok(LoadedResults { results, connection: self.clone(), page_size })
    }

    async fn fetch(&self, cursor: i32, page_size: usize, timeout: u64) -> anyhow::Result<QueryResult> {
        match self {
            Self::Managed(query) => query.fetch_page(cursor, page_size, timeout).await,
            Self::Shared(session) => {
                let mut driver = session.driver.lock().await;
                if timeout > 0 {
                    tokio::time::timeout(std::time::Duration::from_secs(timeout), driver.fetch_page(cursor, page_size))
                        .await.map_err(|_| anyhow::anyhow!("Loading more rows timed out"))?
                } else { driver.fetch_page(cursor, page_size).await }
            }
        }
    }

    fn close_later(&self, cursor: i32) {
        let connection = self.clone();
        crate::runtime::rt().spawn(async move {
            let cleanup = async move {
                match connection {
                    Self::Managed(query) => query.close_cursor(cursor).await,
                    Self::Shared(session) => session.driver.lock().await.close_cursor(cursor).await,
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), cleanup).await;
        });
    }
}

struct ResultCursor { id: i32, connection: PageConnection }

impl Drop for ResultCursor {
    fn drop(&mut self) { self.connection.close_later(self.id); }
}

struct LoadedResults { results: Vec<QueryResult>, connection: PageConnection, page_size: usize }

impl Drop for LoadedResults {
    fn drop(&mut self) {
        for result in &self.results {
            if let Some(cursor) = result.cursor { self.connection.close_later(cursor); }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellView {
    Table,
    Chart,
    Plan,
}

/// One statement's outcome.
pub struct ResultView {
    pub result: QueryResult,
    pub rows: Vec<Vec<Option<String>>>,
    pub grid: GridState,
    pub sort: Vec<(usize, bool)>,
    /// Column metadata with value profiles, computed once per result.
    pub meta: Vec<grid::ColMeta>,
    pub view: CellView,
    pub collapsed: bool,
    pub chart: Option<ChartSpec>,
    pub plan: Vec<PlanNode>,
    cursor: Option<ResultCursor>,
    page_task: Option<Task<anyhow::Result<QueryResult>>>,
    page_error: Option<String>,
    page_size: usize,
}

/// A label column plus numeric series, when the rows chart well.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartSpec {
    pub label: usize,
    pub series: Vec<usize>,
    pub line: bool,
}

/// One line of a query plan.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub depth: usize,
    pub label: String,
    /// Total cost (Postgres) or 1.0 (SQLite, which has none).
    pub cost: f64,
    pub rows: Option<f64>,
    pub warn: Option<String>,
}

impl ResultView {
    fn new(result: QueryResult, dialect: Dialect, connection: PageConnection, page_size: usize) -> Self {
        let cursor = result.cursor.map(|id| ResultCursor { id, connection });
        let rows = result.rows.clone();
        let mut meta = grid::result_meta(&result);
        grid::profile_all(&mut meta, &rows);
        let plan = parse_plan(&result, dialect);
        let chart = chart_spec(&meta, rows.len());
        let view = if !plan.is_empty() { CellView::Plan } else { CellView::Table };
        Self { result, rows, grid: GridState::default(), sort: vec![], meta, view, collapsed: false, chart, plan, cursor, page_task: None, page_error: None, page_size }
    }
}

/// Bar or line chart when the first text/date column labels one or more numeric columns.
pub fn chart_spec(meta: &[grid::ColMeta], rows: usize) -> Option<ChartSpec> {
    use grid::ProfileKind as K;
    if !(2..=2000).contains(&rows) || meta.len() < 2 {
        return None;
    }
    let kind = |i: usize| meta[i].profile.as_ref().map(|p| p.kind).unwrap_or_default();
    let label = (0..meta.len()).find(|&i| matches!(kind(i), K::Temporal | K::Categorical | K::Text | K::Unique))?;
    let series: Vec<usize> = (0..meta.len()).filter(|&i| i != label && kind(i) == K::Numeric).take(4).collect();
    if series.is_empty() {
        return None;
    }
    Some(ChartSpec { label, series, line: kind(label) == K::Temporal || rows > 40 })
}

/// Reads Postgres' text EXPLAIN or SQLite's EXPLAIN QUERY PLAN into indented nodes.
pub fn parse_plan(r: &QueryResult, d: Dialect) -> Vec<PlanNode> {
    match d {
        Dialect::Postgres if r.columns.len() == 1 && r.columns[0].eq_ignore_ascii_case("QUERY PLAN") => {
            let mut out = Vec::new();
            for row in &r.rows {
                let Some(line) = row.first().cloned().flatten() else { continue };
                let indent = line.len() - line.trim_start().len();
                let t = line.trim_start().trim_start_matches("->").trim();
                if t.is_empty() || !(t.contains("(cost=") || out.is_empty()) {
                    continue;
                }
                let label = t.split("  (").next().unwrap_or(t).trim().to_string();
                let num = |key: &str| -> Option<f64> {
                    let i = t.find(key)? + key.len();
                    let rest = &t[i..];
                    let end = rest.find(|c: char| c == ' ' || c == ')').unwrap_or(rest.len());
                    rest[..end].split("..").last()?.parse().ok()
                };
                let cost = num("cost=").unwrap_or(0.0);
                let rows = num("rows=");
                let warn = (label.starts_with("Seq Scan") && rows.unwrap_or(0.0) > 10_000.0).then(|| format!("{label} reads every row; an index on the filtered column would avoid it"));
                out.push(PlanNode { depth: indent / 2, label, cost, rows, warn });
            }
            out
        }
        Dialect::Sqlite if r.col("detail").is_some() && r.col("parent").is_some() => {
            let (id_c, parent_c, detail_c) = (r.col("id").unwrap_or(0), r.col("parent").unwrap_or(1), r.col("detail").unwrap_or(3));
            let mut depth_of: std::collections::HashMap<String, usize> = Default::default();
            r.rows
                .iter()
                .map(|row| {
                    let id = row.get(id_c).cloned().flatten().unwrap_or_default();
                    let parent = row.get(parent_c).cloned().flatten().unwrap_or_default();
                    let depth = depth_of.get(&parent).map(|d| d + 1).unwrap_or(0);
                    depth_of.insert(id, depth);
                    let label = row.get(detail_c).cloned().flatten().unwrap_or_default();
                    let warn = (label.starts_with("SCAN") && !label.contains("USING")).then(|| format!("{label}: a full scan; consider an index"));
                    PlanNode { depth, label, cost: 1.0, rows: None, warn }
                })
                .collect()
        }
        _ => vec![],
    }
}

pub struct QueryTab {
    pub id: u64,
    pub title: String,
    pub sql: String,
    pub editor: SqlEditor,
    pub results: Vec<ResultView>,
    /// Statements that returned no rows: (ok, text).
    pub messages: Vec<(bool, String)>,
    task: Option<Task<anyhow::Result<LoadedResults>>>,
    pub auto_commit: bool,
    managed: Option<ManagedQuery>,
    finish_task: Option<Task<anyhow::Result<()>>>,
    finish_message: &'static str,
    pub transaction_error: Option<String>,
    running_sql: String,
    pub saved_id: Option<uuid::Uuid>,
    pub file_path: Option<std::path::PathBuf>,
    pub dirty: bool,
    /// Elapsed milliseconds of recent runs of this tab, newest last.
    pub runs: Vec<u64>,
    ask: String,
    ask_task: Option<Task<anyhow::Result<String>>>,
    ask_answer: Option<Result<String, String>>,
}

fn script_title(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("script.sql")
        .to_string()
}

impl QueryTab {
    pub fn new(id: u64, title: String, sql: String) -> Self {
        Self {
            id,
            title,
            sql,
            editor: SqlEditor::new(egui::Id::unique(("sql-editor", id))),
            results: vec![],
            messages: vec![],
            task: None,
            auto_commit: false,
            managed: None,
            finish_task: None,
            finish_message: "",
            transaction_error: None,
            running_sql: String::new(),
            saved_id: None,
            file_path: None,
            dirty: false,
            runs: vec![],
            ask: String::new(),
            ask_task: None,
            ask_answer: None,
        }
    }

    pub fn from_file(id: u64, path: std::path::PathBuf, sql: String) -> Self {
        let mut tab = Self::new(id, script_title(&path), sql);
        tab.file_path = Some(path);
        tab
    }

    pub fn is_blank_scratch(&self) -> bool {
        self.sql.trim().is_empty()
            && !self.dirty
            && self.file_path.is_none()
            && self.saved_id.is_none()
            && !self.is_running()
            && !self.has_pending_transaction()
            && self.results.is_empty()
            && self.messages.is_empty()
    }

    pub fn attach_file(&mut self, path: std::path::PathBuf, sql: String) {
        self.title = script_title(&path);
        self.sql = sql;
        self.file_path = Some(path);
        self.saved_id = None;
        self.dirty = false;
        self.editor.reset_cursor();
    }

    pub fn is_running(&self) -> bool {
        self.task.is_some()
    }

    pub fn transaction_busy(&self) -> bool { self.task.is_some() || self.finish_task.is_some() }
    pub fn has_pending_transaction(&self) -> bool {
        self.managed.as_ref().is_some_and(|query| query.pending()) || (!self.auto_commit && self.managed.is_some() && self.is_running())
    }
    pub fn transaction_state(&self) -> TransactionState { self.managed.as_ref().map(|query| query.state()).unwrap_or(TransactionState::Idle) }
    pub fn reset_connection(&mut self) { if !self.has_pending_transaction() && !self.transaction_busy() { self.managed = None; } }
    pub fn cancel(&self, session: &crate::runtime::Session) {
        if let Some(query) = &self.managed { if !self.auto_commit { query.cancel(); return; } }
        session.cancel();
    }
    pub fn finish_transaction(&mut self, ctx: &egui::Context, commit: bool) {
        if self.transaction_busy() { return; }
        let Some(query) = self.managed.clone() else { return };
        self.stop_paging();
        self.transaction_error = None;
        self.finish_message = if commit { "Transaction committed" } else { "Transaction rolled back" };
        self.finish_task = Some(Task::spawn(ctx, async move { query.finish(commit).await }));
    }
    pub fn abandon_transaction(&mut self, ctx: &egui::Context) {
        if self.transaction_busy() { return; }
        let Some(query) = self.managed.clone() else { return };
        self.stop_paging();
        self.transaction_error = None;
        self.finish_message = "Connection closed; the previous transaction outcome remains unknown";
        self.finish_task = Some(Task::spawn(ctx, async move { query.abandon().await; Ok(()) }));
    }
    pub fn poll_transaction(&mut self) {
        if let Some(result) = take(&mut self.finish_task) {
            match result {
                Ok(()) => self.messages.push((true, self.finish_message.into())),
                Err(error) => { let error = format!("{error:#}"); self.transaction_error = Some(error.clone()); self.messages.push((false, error)); }
            }
        }
    }

    /// The text that "Run current" would execute: the selection, or the statement under the caret.
    pub fn current_sql(&self) -> String {
        if let Some(sel) = self.editor.selected_text(&self.sql) {
            return sel.to_string();
        }
        match self.editor.current_statement(&self.sql) {
            Some((s, e)) => self.sql[s..e].trim().to_string(),
            None => self.sql.trim().to_string(),
        }
    }

    /// Called by the workspace once parameters are bound and safe mode approved.
    pub fn start(&mut self, sql: String, cx: &TabCtx, cfg: ConnectionConfig, schema: String) {
        if sql.trim().is_empty() || self.transaction_busy() {
            return;
        }
        cx.session.log(sql.clone(), true);
        self.stop_paging();
        self.running_sql = sql.clone();
        let timeout = cx.settings.query_timeout_secs;
        let page_size = cx.settings.page_size.max(1);
        let connection = if !self.auto_commit && query_transaction::supported(&cfg) {
            let query = self.managed.get_or_insert_with(|| ManagedQuery::new(cfg, schema)).clone();
            query.prepare_run();
            PageConnection::Managed(query)
        } else { PageConnection::Shared(cx.session.clone()) };
        self.task = Some(Task::spawn(cx.ctx, async move { connection.run(&sql, timeout, page_size).await }));
    }

    fn stop_paging(&mut self) {
        for result in &mut self.results {
            result.cursor = None;
            result.result.cursor = None;
            result.result.cursor_owner = None;
            result.page_task = None;
        }
    }

    fn poll_pages(&mut self) {
        for result in &mut self.results {
            if let Some(page) = take(&mut result.page_task) {
                match page {
                    Ok(page) => {
                        if page.columns != result.result.columns {
                            result.page_error = Some("Result columns changed; run the query again".into());
                            result.cursor = None;
                            result.result.cursor = None;
                            result.result.cursor_owner = None;
                            continue;
                        }
                        result.result.cursor = page.cursor;
                        if page.cursor.is_none() { result.cursor = None; result.result.cursor_owner = None; }
                        result.result.elapsed_ms += page.elapsed_ms;
                        result.result.rows.extend(page.rows.clone());
                        result.rows.extend(page.rows);
                        if let Some(&(column, ascending)) = result.sort.first() { grid::sort_rows(&mut result.rows, column, ascending); }
                        grid::profile_all(&mut result.meta, &result.rows);
                    }
                    Err(error) => {
                        result.page_error = Some(format!("{error:#}"));
                        result.cursor = None;
                        result.result.cursor = None;
                        result.result.cursor_owner = None;
                    }
                }
            }
        }
    }

    pub(super) fn poll(&mut self, cx: &mut TabCtx) {
        self.poll_transaction();
        self.poll_pages();
        if let Some(r) = take(&mut self.ask_task) {
            self.ask_answer = Some(r.map_err(|e| format!("{e:#}")));
        }
        let Some(task) = &self.task else { return };
        let elapsed = task.started.elapsed().as_millis() as u64;
        let Some(r) = take(&mut self.task) else { return };
        let sql = std::mem::take(&mut self.running_sql);
        let dialect = cx.session.dialect();
        self.runs.push(elapsed);
        if self.runs.len() > 24 {
            self.runs.remove(0);
        }
        match r {
            Ok(mut results) => {
                self.messages.clear();
                let mut views = Vec::new();
                for (i, res) in std::mem::take(&mut results.results).into_iter().enumerate() {
                    if res.has_rows() {
                        views.push(ResultView::new(res, dialect, results.connection.clone(), results.page_size));
                    } else {
                        let what = match (res.affected, &res.message) {
                            (Some(n), _) => format!("{n} row{} affected", if n == 1 { "" } else { "s" }),
                            (None, Some(m)) => m.clone(),
                            _ => "OK".into(),
                        };
                        self.messages.push((true, format!("[{}] {what} · {} ms · {}", i + 1, res.elapsed_ms, crate::db::sqlgen::ellipsize(&res.sql, 160))));
                    }
                }
                self.results = views;
                cx.actions.push(WsAction::RecordHistory { sql, elapsed_ms: elapsed, ok: true });
                if crate::db::statements(&self.sql).iter().any(|s| is_ddl(s)) {
                    cx.actions.push(WsAction::RefreshObjects);
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                cx.session.log(format!("-- error: {msg}"), false);
                self.messages = vec![(false, msg)];
                self.results.clear();
                cx.actions.push(WsAction::RecordHistory { sql, elapsed_ms: elapsed, ok: false });
            }
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, cx: &mut TabCtx, catalog: &Catalog, context_ready: bool) {
        self.poll(cx);
        let pal = p();
        let dialect = cx.session.dialect();

        // Editor bar: Run leads, the rest are quiet; position and transaction mode on the right.
        egui::Frame::new().inner_margin(egui::Margin { left: 12, right: 12, top: 8, bottom: 8 }).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(32.0);
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let ready = context_ready && !self.transaction_busy();
                if self.is_running() {
                    if super::btn_icon(ui, Icon::Stop, "Stop", "⌘.", super::BtnKind::Secondary).clicked() {
                        self.cancel(cx.session);
                    }
                    if let Some(t) = &self.task {
                        ui.label(RichText::new(format!("{:.1}s", t.started.elapsed().as_secs_f32())).font(egui::FontId::monospace(12.0)).color(pal.text_dim));
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                    }
                } else {
                    let run = ui.add_enabled_ui(ready, |ui| super::btn_icon(ui, Icon::Play, "Run", "⌘↵", super::BtnKind::Primary)).inner;
                    if run.on_hover_text("Run the statement under the caret, or the selection").clicked() {
                        cx.actions.push(WsAction::RunQuery { tab_id: self.id, sql: self.current_sql() });
                    }
                    if ui.add_enabled_ui(ready, |ui| super::btn(ui, "Run all", super::BtnKind::Secondary)).inner.on_hover_text("Run every statement (⌘⇧↵)").clicked() {
                        cx.actions.push(WsAction::RunQuery { tab_id: self.id, sql: self.sql.clone() });
                    }
                }
                if super::btn(ui, "Open", super::BtnKind::Secondary).on_hover_text("Open SQL file… (⌘O)").clicked() {
                    cx.actions.push(WsAction::OpenSqlFile);
                }
                if !matches!(dialect, Dialect::Redis | Dialect::Mongo) && super::btn(ui, "Format", super::BtnKind::Secondary).on_hover_text("Format (⌘⇧F)").clicked() {
                    self.editor.format(&mut self.sql, cx.settings.uppercase_keywords, cx.settings.tab_width);
                    self.dirty = true;
                }
                let (save_label, save_hint) = match &self.file_path {
                    Some(path) => (if self.dirty { "Save" } else { "Saved" }, format!("Save to {} (⌘S)", path.display())),
                    None => (if self.saved_id.is_some() { "Saved" } else { "Save" }, "Save to Queries (⌘S)".to_string()),
                };
                if super::btn(ui, save_label, super::BtnKind::Secondary).on_hover_text(save_hint).clicked() {
                    cx.actions.push(WsAction::SaveQuery(self.id));
                }
                if let Some(prefix) = explain_prefix(dialect) {
                    if super::btn(ui, "Explain", super::BtnKind::Secondary).on_hover_text("Show the query plan").clicked() {
                        let sql = format!("{prefix} {}", self.current_sql());
                        cx.actions.push(WsAction::RunQuery { tab_id: self.id, sql });
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let before = &self.sql[..char_byte(&self.sql, self.editor.cursor_char)];
                    let line = before.matches('\n').count() + 1;
                    let col = before.rsplit('\n').next().map(|l| l.chars().count()).unwrap_or(0) + 1;
                    ui.label(RichText::new(format!("Ln {line}, Col {col}")).font(egui::FontId::monospace(12.0)).color(pal.text_faint));
                    let supported = query_transaction::supported(&cx.session.cfg);
                    if supported {
                        if !self.auto_commit {
                            let state = self.transaction_state();
                            if ui.add_enabled_ui(self.has_pending_transaction() && !self.transaction_busy(), |ui| super::btn(ui, "Rollback", super::BtnKind::Secondary)).inner.clicked() {
                                self.finish_transaction(cx.ctx, false);
                            }
                            if ui.add_enabled_ui(state == TransactionState::Active && !self.transaction_busy(), |ui| super::btn(ui, "Commit", super::BtnKind::Secondary)).inner.clicked() {
                                self.finish_transaction(cx.ctx, true);
                            }
                            let status = if self.finish_task.is_some() { "Finishing…" } else { match state { TransactionState::Idle => "Starts on Run", TransactionState::Active => "Pending", TransactionState::Failed => "Failed, roll back", TransactionState::Unknown => "Outcome unknown" } };
                            ui.label(RichText::new(status).font(egui::FontId::monospace(12.0)).color(if state == TransactionState::Idle { pal.text_faint } else { pal.warning }));
                            if state == TransactionState::Unknown && !self.transaction_busy() && super::btn(ui, "Close connection…", super::BtnKind::Ghost).clicked() {
                                cx.actions.push(WsAction::ResolveUncertain(self.id));
                            }
                        }
                        let mut auto_commit = self.auto_commit;
                        let changed = ui.add_enabled_ui(!self.transaction_busy(), |ui| super::form::switch(ui, &mut auto_commit, "Auto-commit")).inner;
                        if changed {
                            cx.actions.push(WsAction::SetAutoCommit { tab: self.id, enabled: auto_commit });
                        }
                        ui.label(RichText::new("Auto-commit").color(pal.text_dim)).on_hover_text("When off, changes stay pending until Commit or Rollback");
                    }
                    if self.runs.len() > 1 {
                        run_sparkline(ui, &self.runs);
                    }
                });
            });
        });
        ui.painter().hline(ui.max_rect().x_range(), ui.cursor().top(), Stroke::new(1.0, super::line()));

        if let Some(path) = self.file_path.clone() {
            let full_path = path.display().to_string();
            let bar = egui::Frame::new()
                .fill(pal.sidebar)
                .inner_margin(egui::Margin { left: 12, right: 12, top: 2, bottom: 2 })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(24.0);
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let (ir, _) = ui.allocate_exact_size(vec2(14.0, 14.0), egui::Sense::hover());
                        paint_icon(ui.painter(), ir, Icon::Folder, pal.text_dim);
                        let path_budget = (ui.available_width() - if self.dirty { 230.0 } else { 160.0 }).max(80.0);
                        let shown = super::home::ellipsize_to(ui.painter(), &full_path, egui::FontId::monospace(11.5), path_budget);
                        let path_resp = ui.add(egui::Label::new(RichText::new(shown).font(egui::FontId::monospace(11.5)).color(pal.text_dim)).sense(egui::Sense::click()));
                        if path_resp.on_hover_text(format!("{full_path}\nClick to copy path")).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            super::copy(cx.ctx, full_path.clone());
                            cx.actions.push(WsAction::Toast(ToastKind::Info, "Copied file path".into()));
                        }
                        if self.dirty {
                            ui.label(faint("Modified").size(11.5));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if super::btn(ui, "Reload", super::BtnKind::Ghost).on_hover_text("Reload script from disk").clicked() {
                                cx.actions.push(WsAction::ReloadSqlFile(self.id));
                            }
                            if super::btn(ui, "Save as…", super::BtnKind::Ghost).on_hover_text("Save to a different SQL file (⌘⇧S)").clicked() {
                                cx.actions.push(WsAction::SaveQueryAsFile(self.id));
                            }
                        });
                    });
                });
            ui.painter().hline(bar.response.rect.x_range(), bar.response.rect.bottom() - 0.5, Stroke::new(1.0, super::line()));
        }

        let has_results = !self.results.is_empty() || !self.messages.is_empty();
        let mut ev = Default::default();
        let mut editor_panel = |ui: &mut Ui, me: &mut Self, ev: &mut super::editor::EditorEvents| {
            if cx.settings.ai_enabled {
                egui::Panel::bottom(egui::Id::unique(("ask", me.id))).frame(egui::Frame::new().inner_margin(egui::Margin { left: 12, right: 12, top: 6, bottom: 10 })).show(ui, |ui| me.ask_ui(ui, cx, catalog));
            }
            *ev = me.editor.show(ui, &mut me.sql, catalog, cx.settings.editor_font_size, cx.settings.uppercase_keywords, cx.settings.auto_close_brackets);
        };
        if has_results {
            egui::Panel::top(egui::Id::unique(("qsplit", self.id)))
                .resizable(true)
                .default_size(ui.available_height() * 0.42)
                .min_size(90.0)
                .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 6)))
                .show(ui, |ui| editor_panel(ui, self, &mut ev));
        } else {
            egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 6)).show(ui, |ui| {
                ui.set_min_height(ui.available_height());
                editor_panel(ui, self, &mut ev);
            });
        }
        if ev.changed {
            self.dirty = true;
        }
        if let Some(database) = ev.completion_database {
            cx.actions.push(WsAction::LoadCompletionCatalog(database));
        }
        if ev.run_current && context_ready && !self.transaction_busy() {
            cx.actions.push(WsAction::RunQuery { tab_id: self.id, sql: self.current_sql() });
        }
        if ev.run_all && context_ready && !self.transaction_busy() {
            cx.actions.push(WsAction::RunQuery { tab_id: self.id, sql: self.sql.clone() });
        }
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::F)) {
            self.editor.format(&mut self.sql, cx.settings.uppercase_keywords, cx.settings.tab_width);
        }
        if has_results {
            self.results_ui(ui, cx);
        }
    }

    fn ask_ui(&mut self, ui: &mut Ui, cx: &mut TabCtx, catalog: &Catalog) {
        let pal = p();
        let well = if pal.dark { Color32::from_black_alpha(70) } else { Color32::from_black_alpha(8) };
        egui::Frame::new().fill(well).stroke(Stroke::new(1.0, pal.glass_stroke)).corner_radius(CornerRadius::same(10)).inner_margin(egui::Margin::symmetric(12, 6)).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 22.0), egui::Sense::hover());
                paint_icon(ui.painter(), egui::Rect::from_center_size(r.center(), vec2(15.0, 15.0)), Icon::Sparkle, pal.accent);
                let resp = ui.add(crate::ui::line_edit(&mut self.ask).hint_text(faint("Ask in plain words, e.g. customers with 3+ orders this month")).frame(egui::Frame::NONE).desired_width(ui.available_width() - 30.0));
                if self.ask_task.is_some() {
                    ui.add(egui::Spinner::new().size(13.0).color(pal.accent));
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.ask.trim().is_empty() && self.ask_task.is_none() {
                    let fut = super::assistant::ask_for_sql(cx.settings, cx.store, cx.session.cfg.driver.label(), &cx.session.cfg.database, catalog, self.ask.trim());
                    self.ask_task = Some(Task::spawn(cx.ctx, fut));
                    self.ask_answer = None;
                }
            });
            match self.ask_answer.clone() {
                Some(Ok(sql)) => {
                    ui.add_space(6.0);
                    egui::Frame::new().fill(pal.editor_bg).corner_radius(CornerRadius::same(10)).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let mut t = sql.as_str();
                        let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, _w: f32| ui.fonts_mut(|f| f.layout_job(super::editor::highlight(buf.as_str(), egui::FontId::monospace(12.5), None)));
                        ui.add(egui::TextEdit::multiline(&mut t).code_editor().desired_rows(1).desired_width(f32::INFINITY).frame(egui::Frame::NONE).layouter(&mut layouter));
                    });
                    ui.horizontal(|ui| {
                        ui.label(faint("Only table and column names were sent. No row data left this machine.").size(11.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if super::primary_button(ui, "  Insert  ").clicked() {
                                if !self.sql.trim().is_empty() && !self.sql.trim_end().ends_with(';') {
                                    self.sql.push(';');
                                }
                                if !self.sql.is_empty() {
                                    self.sql.push_str("\n\n");
                                }
                                self.sql.push_str(sql.trim());
                                self.dirty = true;
                                self.ask_answer = None;
                                self.ask.clear();
                            }
                            if ui.button("Dismiss").clicked() {
                                self.ask_answer = None;
                            }
                        });
                    });
                }
                Some(Err(e)) => {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(e).size(12.0).color(pal.danger));
                        if ui.small_button("Dismiss").clicked() {
                            self.ask_answer = None;
                        }
                    });
                }
                None => {}
            }
        });
    }

    fn results_ui(&mut self, ui: &mut Ui, cx: &mut TabCtx) {
        let pal = p();
        let many = self.results.len() + usize::from(!self.messages.is_empty()) > 1;
        if !many && self.results.len() == 1 && self.messages.is_empty() {
            if self.cell_ui(ui, cx, 0, false) {
                self.results.remove(0);
            }
            return;
        }
        let panel_w = ui.available_width().max(120.0);
        let mut clear_messages = false;
        let mut close_result: Option<usize> = None;
        egui::ScrollArea::vertical().id_salt(("cells", self.id)).auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::new().show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if !self.messages.is_empty() {
                    let failed = self.messages.iter().any(|(ok, _)| !ok);
                    let tone = if failed { pal.danger } else { pal.success };
                    let card_w = (panel_w - 24.0 - 14.0).max(120.0);
                    let inner_w = (card_w - 28.0).max(80.0);
                    let text_col_w = (inner_w - 40.0).max(60.0);
                    egui::Frame::new()
                        .inner_margin(egui::Margin { left: 12, right: 12, top: 8, bottom: 10 })
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(tone.r(), tone.g(), tone.b(), 22))
                                .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(tone.r(), tone.g(), tone.b(), 70)))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(egui::Margin::symmetric(14, 10))
                                .show(ui, |ui| {
                                    ui.set_width(inner_w);
                                    ui.set_max_width(inner_w);
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        ui.allocate_ui(vec2(text_col_w, 0.0), |ui| {
                                            ui.set_max_width(text_col_w);
                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 6.0;
                                                for (ok, m) in &self.messages {
                                                    ui.horizontal_top(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 8.0;
                                                        let (ir, _) = ui.allocate_exact_size(vec2(12.0, 15.0), egui::Sense::hover());
                                                        paint_icon(
                                                            ui.painter(),
                                                            egui::Rect::from_center_size(ir.center(), vec2(12.0, 12.0)),
                                                            if *ok { Icon::Check } else { Icon::Close },
                                                            if *ok { pal.success } else { pal.danger },
                                                        );
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(m)
                                                                    .font(egui::FontId::monospace(12.0))
                                                                    .color(if *ok { pal.text } else { super::readable_on_tint(pal.danger) }),
                                                            )
                                                            .wrap(),
                                                        );
                                                    });
                                                }
                                                if failed {
                                                    ui.horizontal(|ui| {
                                                        if ui.small_button("Copy error").clicked() {
                                                            ui.ctx().copy_text(self.messages.iter().map(|(_, m)| m.clone()).collect::<Vec<_>>().join("\n"));
                                                        }
                                                    });
                                                }
                                            });
                                        });
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                            if super::tool_button(ui, Icon::Close, "Close messages", false).clicked() {
                                                clear_messages = true;
                                            }
                                        });
                                    });
                                });
                        });
                }
                let n = self.results.len();
                for idx in 0..n {
                    if self.cell_ui(ui, cx, idx, many) {
                        close_result = Some(idx);
                    }
                }
            });
        });
        if clear_messages {
            self.messages.clear();
        }
        if let Some(idx) = close_result {
            self.results.remove(idx);
        }
    }

    fn cell_ui(&mut self, ui: &mut Ui, cx: &mut TabCtx, idx: usize, many: bool) -> bool {
        let pal = p();
        let id = self.id;
        let rv = &mut self.results[idx];
        let mut close = false;
        egui::Frame::new().show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Result header: 40 px on s1 between hairlines.
            let head = egui::Frame::new().fill(pal.sidebar).inner_margin(egui::Margin { left: 12, right: 8, top: 4, bottom: 4 }).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_min_height(32.0);
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (r, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), egui::Sense::click());
                    let t = ui.ctx().animate_bool_with_time(resp.id.with("open"), !rv.collapsed, super::motion::SETTLE as f32);
                    super::home::paint_chevron(ui.painter(), egui::Rect::from_center_size(r.center(), vec2(12.0, 12.0)), t, pal.text_dim);
                    if resp.on_hover_text(if rv.collapsed { "Show results" } else { "Hide results" }).clicked() {
                        rv.collapsed = !rv.collapsed;
                    }
                    let (cr, _) = ui.allocate_exact_size(vec2(12.0, 12.0), egui::Sense::hover());
                    paint_icon(ui.painter(), cr, Icon::Check, pal.text_dim);
                    ui.label(RichText::new(format!("{} ms · {} row{}{}", rv.result.elapsed_ms, rv.rows.len(), if rv.rows.len() == 1 { "" } else { "s" }, if rv.cursor.is_some() { " loaded" } else { "" })).font(egui::FontId::monospace(12.0)).color(pal.text_dim));
                    if rv.page_task.is_some() {
                        ui.label(RichText::new("Loading more…").size(12.0).color(pal.text_dim));
                    }
                    if let Some(error) = &rv.page_error {
                        ui.label(RichText::new("Loading stopped").size(12.0).color(pal.danger)).on_hover_text(error);
                    }
                    let w = (ui.available_width() - 276.0).max(40.0);
                    ui.add_sized([w, 18.0], egui::Label::new(RichText::new(crate::db::sqlgen::ellipsize(&rv.result.sql.replace('\n', " "), 160)).font(egui::FontId::monospace(12.0)).color(pal.text_faint)).truncate());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if super::tool_button(ui, Icon::Close, "Close result", false).clicked() {
                            close = true;
                        }
                        if super::tool_button(ui, Icon::Export, "Export this result…", false).clicked() {
                            cx.actions.push(WsAction::ExportResult { columns: rv.result.columns.clone(), rows: rv.rows.clone() });
                        }
                        let mut views = vec![(CellView::Table, "Table")];
                        if rv.chart.is_some() {
                            views.push((CellView::Chart, "Chart"));
                        }
                        if !rv.plan.is_empty() {
                            views.push((CellView::Plan, "Plan"));
                        }
                        if views.len() > 1 {
                            let mut v = rv.view;
                            if super::form::seg_well(ui, &mut v, &views, 0.0) {
                                rv.view = v;
                            }
                        }
                    });
                });
            });
            let hr = head.response.rect;
            ui.painter().hline(hr.x_range(), hr.top() + 0.5, Stroke::new(1.0, super::line()));
            ui.painter().hline(hr.x_range(), hr.bottom() - 0.5, Stroke::new(1.0, super::line()));
            if rv.collapsed {
                return;
            }
            let row_h = (cx.settings.grid_font_size + 9.5).round();
            let natural = row_h * (rv.rows.len() as f32 + 3.2) + 20.0;
            let height = if many { natural.clamp(140.0, 380.0) } else { ui.available_height().max(0.0) };
            match rv.view {
                CellView::Chart => {
                    if let Some(spec) = rv.chart.clone() {
                        egui::Frame::new().inner_margin(egui::Margin::same(12)).show(ui, |ui| chart_ui(ui, rv, &spec, id, idx, height.min(320.0)));
                    }
                }
                CellView::Plan => {
                    egui::Frame::new().inner_margin(egui::Margin::same(14)).show(ui, |ui| plan_ui(ui, &rv.plan));
                }
                CellView::Table => {
                    ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
                        let opts = grid::GridOptions {
                            id: egui::Id::unique(("result-grid", id, idx)),
                            editable: false,
                            null_text: &cx.settings.null_display,
                            font_size: cx.settings.grid_font_size,
                            row_height: None,
                            show_row_numbers: cx.settings.show_row_numbers,
                            alternating_rows: cx.settings.alternating_rows,
                        };
                        let src = ResultSource { meta: rv.meta.clone(), rows: &rv.rows, sort: &rv.sort };
                        let events = grid::show(ui, &src, &mut rv.grid, &opts);
                        for ev in events {
                            handle_grid_event(rv, ev, cx);
                        }
                        if rv.grid.near_end && rv.page_task.is_none() && rv.page_error.is_none() {
                            if let Some(cursor) = &rv.cursor {
                                let id = cursor.id;
                                let connection = cursor.connection.clone();
                                let page_size = rv.page_size;
                                let timeout = cx.settings.query_timeout_secs;
                                rv.page_task = Some(Task::spawn(cx.ctx, async move { connection.fetch(id, page_size, timeout).await }));
                            }
                        }
                    });
                }
            }
        });
        close
    }
}

fn handle_grid_event(rv: &mut ResultView, ev: GridEvent, cx: &mut TabCtx) {
    match ev {
        GridEvent::Sort { col, ascending, .. } => {
            let cur = rv.sort.first().filter(|(c, _)| *c == col).map(|(_, a)| *a);
            let asc = ascending.unwrap_or(!matches!(cur, Some(true)));
            rv.sort = vec![(col, asc)];
            grid::sort_rows(&mut rv.rows, col, asc);
        }
        GridEvent::CopyCells => {
            let src = ResultSource { meta: rv.meta.clone(), rows: &rv.rows, sort: &rv.sort };
            let rows = grid::selection_rows(&rv.grid);
            let text = if rows.len() > 1 {
                grid::format_rows(&src, &rows, grid::CopyFormat::Tsv, &cx.settings.null_display, None)
            } else if let Some((r, c)) = rv.grid.cursor {
                grid::cell_value(&src, r, c).unwrap_or_else(|| cx.settings.null_display.clone())
            } else {
                String::new()
            };
            super::copy(cx.ctx, text);
        }
        GridEvent::CopyRows(fmt) => {
            let src = ResultSource { meta: rv.meta.clone(), rows: &rv.rows, sort: &rv.sort };
            let rows = grid::selection_rows(&rv.grid);
            super::copy(cx.ctx, grid::format_rows(&src, &rows, fmt, &cx.settings.null_display, None));
            cx.actions.push(WsAction::Toast(ToastKind::Info, format!("Copied {} rows", rows.len())));
        }
        GridEvent::CopyColumnName(c) => super::copy(cx.ctx, rv.result.columns[c].clone()),
        GridEvent::HideColumn(c) => {
            rv.grid.hidden.insert(c);
        }
        GridEvent::QuickLook { row, col } => {
            let v = rv.rows.get(row).and_then(|r| r.get(col)).cloned().flatten().unwrap_or_default();
            cx.actions.push(WsAction::QuickLookText { title: rv.result.columns[col].clone(), text: v });
        }
        _ => {}
    }
}

fn chart_ui(ui: &mut Ui, rv: &ResultView, spec: &ChartSpec, id: u64, idx: usize, height: f32) {
    let pal = p();
    let labels: Vec<String> = rv.rows.iter().map(|r| r.get(spec.label).cloned().flatten().unwrap_or_default()).collect();
    let num = |r: &Vec<Option<String>>, c: usize| r.get(c).cloned().flatten().and_then(|s| s.trim().parse::<f64>().ok());
    let lbl = labels.clone();
    let plot = egui_plot::Plot::new(("cell-chart", id, idx))
        .height(height)
        .allow_drag(false)
        .allow_scroll(false)
        .show_background(false)
        .legend(egui_plot::Legend::default())
        .x_axis_formatter(move |m, _| lbl.get(m.value.round() as usize).filter(|_| (m.value - m.value.round()).abs() < 1e-6).map(|s| grid::first_line(s, 14)).unwrap_or_default());
    plot.show(ui, |pu| {
        for (si, &c) in spec.series.iter().enumerate() {
            let color = pal.chart[si % 5];
            let name = rv.result.columns[c].clone();
            if spec.line {
                let pts: Vec<[f64; 2]> = rv.rows.iter().enumerate().filter_map(|(i, r)| num(r, c).map(|y| [i as f64, y])).collect();
                pu.line(egui_plot::Line::new(name, pts).color(color).width(2.0));
            } else {
                let w = 0.8 / spec.series.len() as f64;
                let bars: Vec<egui_plot::Bar> = rv
                    .rows
                    .iter()
                    .enumerate()
                    .filter_map(|(i, r)| num(r, c).map(|y| egui_plot::Bar::new(i as f64 - 0.4 + w * (si as f64 + 0.5), y).width(w * 0.9).fill(color).name(labels[i].clone())))
                    .collect();
                pu.bar_chart(egui_plot::BarChart::new(name, bars).color(color));
            }
        }
    });
}

fn plan_ui(ui: &mut Ui, plan: &[PlanNode]) {
    let pal = p();
    let max = plan.iter().map(|n| n.cost).fold(0.0f64, f64::max).max(1e-9);
    for n in plan {
        ui.horizontal(|ui| {
            ui.add_space(n.depth as f32 * 16.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&n.label).font(egui::FontId::monospace(12.5)).color(if n.warn.is_some() { super::readable_on_tint(pal.accent) } else { pal.text }));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut t = String::new();
                        if n.cost != 1.0 || n.rows.is_some() {
                            t = format!("cost {:.1}", n.cost);
                        }
                        if let Some(r) = n.rows {
                            t.push_str(&format!(" · ~{} rows", super::short_count(r as u64)));
                        }
                        ui.label(RichText::new(t).font(egui::FontId::monospace(11.0)).color(pal.text_faint));
                    });
                });
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), egui::Sense::hover());
                ui.painter().rect_filled(r, CornerRadius::same(3), pal.surface_hover);
                let frac = (n.cost / max).clamp(0.02, 1.0) as f32;
                ui.painter().rect_filled(egui::Rect::from_min_size(r.min, vec2(r.width() * frac, r.height())), CornerRadius::same(3), if n.warn.is_some() { pal.accent } else { pal.accent2 });
            });
        });
        if let Some(w) = &n.warn {
            ui.horizontal(|ui| {
                ui.add_space(n.depth as f32 * 16.0);
                ui.label(RichText::new(w).size(11.5).color(super::readable_on_tint(pal.accent)));
            });
        }
        ui.add_space(8.0);
    }
    if plan.is_empty() {
        ui.label(dim("No plan rows"));
    }
}

/// Tiny bars of this tab's recent run times.
fn run_sparkline(ui: &mut Ui, runs: &[u64]) {
    let pal = p();
    let (r, resp) = ui.allocate_exact_size(vec2(runs.len() as f32 * 5.0, 18.0), egui::Sense::hover());
    let max = *runs.iter().max().unwrap_or(&1) as f32;
    for (i, ms) in runs.iter().enumerate() {
        let h = (*ms as f32 / max.max(1.0) * r.height()).max(2.0);
        let x = r.left() + i as f32 * 5.0;
        let c = if i + 1 == runs.len() { pal.accent } else { pal.text_faint.gamma_multiply(0.6) };
        ui.painter().rect_filled(egui::Rect::from_min_max(egui::pos2(x, r.bottom() - h), egui::pos2(x + 3.0, r.bottom())), CornerRadius::same(1), c);
    }
    resp.on_hover_text(format!("Last {} runs · latest {} ms", runs.len(), runs.last().unwrap_or(&0)));
}

fn char_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

pub fn explain_prefix(d: Dialect) -> Option<&'static str> {
    match d {
        Dialect::Postgres | Dialect::MySql | Dialect::ClickHouse => Some("EXPLAIN"),
        Dialect::Sqlite => Some("EXPLAIN QUERY PLAN"),
        _ => None,
    }
}

pub fn is_ddl(s: &str) -> bool {
    let up = s.trim_start().to_ascii_uppercase();
    ["CREATE ", "DROP ", "ALTER ", "RENAME ", "TRUNCATE "].iter().any(|k| up.starts_with(k))
}

/// `:name` parameters in the order they first appear (Postgres `::casts` are ignored).
pub fn param_names(sql: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let b = sql.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == b'\'' || c == b'"' || c == b'`' {
            quote = Some(c);
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b':' && (i == 0 || b[i - 1] != b':') && b.get(i + 1).map(|n| n.is_ascii_alphabetic() || *n == b'_').unwrap_or(false) {
            let start = i + 1;
            let mut j = start;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = sql[start..j].to_string();
            if !out.contains(&name) {
                out.push(name);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out
}

/// Replaces `:name` with literal values (numbers stay bare, everything else is quoted).
pub fn bind_params(sql: &str, values: &[(String, String)], d: Dialect) -> String {
    let mut out = String::with_capacity(sql.len());
    let b = sql.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == b'\'' || c == b'"' || c == b'`' {
            quote = Some(c);
        } else if c == b':' && (i == 0 || b[i - 1] != b':') && b.get(i + 1).map(|n| n.is_ascii_alphabetic() || *n == b'_').unwrap_or(false) {
            let mut j = i + 1;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = &sql[i + 1..j];
            if let Some((_, v)) = values.iter().find(|(n, _)| n == name) {
                let literal = if v.parse::<f64>().is_ok() || v.eq_ignore_ascii_case("null") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") {
                    v.clone()
                } else {
                    crate::db::sqlgen::lit(d, v)
                };
                out.push_str(&literal);
                i = j;
                continue;
            }
        }
        let ch = sql[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_params_outside_strings_and_casts() {
        let sql = "select * from t where a = :id and b = ':nope' and c::text = :name -- :hidden\n and d = :id";
        assert_eq!(param_names(sql), vec!["id", "name"]);
    }

    #[test]
    fn binds_numbers_bare_and_text_quoted() {
        let sql = "select :id, :name, ':id', x::int";
        let out = bind_params(sql, &[("id".into(), "42".into()), ("name".into(), "O'Neil".into())], Dialect::Postgres);
        assert_eq!(out, "select 42, 'O''Neil', ':id', x::int");
    }

    #[test]
    fn detects_ddl() {
        assert!(is_ddl("  create table x()"));
        assert!(!is_ddl("select 1"));
    }

    #[tokio::test]
    async fn messages_card_fits_inside_panel_and_close_button_clears_messages() {
        let ctx = egui::Context::default();
        let mut cfg = ConnectionConfig::new(crate::model::DriverKind::Sqlite);
        cfg.path = ":memory:".into();
        let session = std::sync::Arc::new(crate::runtime::Session::open(cfg).await.unwrap());
        let settings = crate::model::Settings::default();
        let store = crate::store::Store::for_test(std::env::temp_dir().join(format!("strata-qtab-{}", uuid::Uuid::new_v4())));
        let mut tab = QueryTab::new(1, "ControlReport_insert.sql".into(), String::new());
        tab.messages = vec![
            (false, "Token error: 'The INSERT statement conflicted with the FOREIGN KEY constraint \"FK_ControlReport_ControlReportAccount\". The conflict occurred in database \"ReconciliationConfig\", table \"dbo.ControlReportAccount\".' on server 93d1cea52490 executing on line 3 (code: 547, state: 0, class: 16)".into()),
            (true, "Transaction rolled back".into()),
        ];

        fn collect_rects(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
            match shape {
                egui::Shape::Rect(r) => out.push(r.rect),
                egui::Shape::Vec(shapes) => for s in shapes { collect_rects(s, out); },
                _ => {}
            }
        }

        let mut actions = Vec::new();
        let mut out = ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 400.0))),
            ..Default::default()
        }, |ui| {
            let mut cx = TabCtx { ctx: &ctx, session: &session, settings: &settings, store: &store, actions: &mut actions };
            tab.results_ui(ui, &mut cx);
        });
        out.textures_delta.clear();
        let mut rects = Vec::new();
        for entry in &out.shapes {
            collect_rects(&entry.shape, &mut rects);
        }
        assert!(!rects.is_empty());
        for r in &rects {
            assert!(r.left() >= 0.0 && r.right() <= 900.0, "shape overflowed panel: {r:?}");
        }
        let close_rect = *rects
            .iter()
            .find(|r| (r.width() - 32.0).abs() < 0.5 && (r.height() - 32.0).abs() < 0.5)
            .expect("close button rect should be rendered");
        let pos = close_rect.center();
        for events in [
            vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }],
            vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }],
        ] {
            let mut out = ctx.run_ui(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 400.0))),
                events,
                ..Default::default()
            }, |ui| {
                let mut cx = TabCtx { ctx: &ctx, session: &session, settings: &settings, store: &store, actions: &mut actions };
                tab.results_ui(ui, &mut cx);
            });
            out.textures_delta.clear();
        }
        assert!(tab.messages.is_empty(), "clicking Close messages must clear messages");
    }
}
