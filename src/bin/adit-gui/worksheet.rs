mod search;
use super::{
    completion::{Provider, Session},
    desktop::{CopyCells, NewWorksheet, RunSql, Worker, confirm},
    drafts::Draft,
    grid::Grid,
    tabs::{PageReply, Tab},
};
use adit::{
    conn,
    db::{Db, QUERY_TIMEOUT, Relation, TablePage, error::whole},
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, StyledExt as _,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState, InputEvent},
    resizable::{resizable_panel, v_resizable},
    tab::{Tab as TabItem, TabBar},
    table::{DataTable, TableDelegate as _, TableState},
};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, EntityId, IntoElement, Render, ScrollHandle,
    SharedString, Window, div, prelude::*, px, uniform_list,
};
use std::{future::Future, ops::Range, sync::Arc};

pub(super) enum WorksheetEvent {
    SelectDatabase(Option<String>),
    Connected,
    Edited,
    ClosedDraft,
}

impl gpui_kit::EventEmitter<WorksheetEvent> for Worksheet {}

enum DatabaseList {
    Loading,
    Ready(Vec<String>),
    Failed(String),
}

pub(super) struct Worksheet {
    connection: String,
    pub(super) completion: Option<Session>,
    databases: Option<DatabaseList>,
    worker: Worker,
    db: Option<Arc<Db>>,
    tabs: Vec<Tab>,
    active: usize,
    next_number: usize,
    tab_scroll: ScrollHandle,
    namespace: Option<String>,
    namespaces: Vec<String>,
    tables: Vec<String>,
    catalog_status: String,
    search: Option<search::Picker>,
    connect_error: Option<String>,
    show_details: bool,
    loading: bool,
}

/// Renders the active worksheet's catalog in the connections sidebar.
pub(super) struct CatalogView(Entity<Worksheet>);

impl CatalogView {
    pub fn new(sheet: Entity<Worksheet>, cx: &mut Context<Self>) -> Self {
        cx.observe(&sheet, |_, _, cx| cx.notify()).detach();
        Self(sheet)
    }
}

impl Render for CatalogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0.update(cx, |sheet, cx| {
            if sheet.db.is_some() {
                sheet.catalog(cx).into_any_element()
            } else {
                div().into_any_element()
            }
        })
    }
}

impl Worksheet {
    pub fn new(
        connection: &str,
        worker: Worker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut sheet = Self {
            connection: connection.to_owned(),
            completion: None,
            databases: None,
            worker,
            db: None,
            tabs: vec![Self::draft(1, SharedString::default(), window, cx)],
            active: 0,
            next_number: 2,
            tab_scroll: ScrollHandle::new(),
            namespace: None,
            namespaces: vec![],
            tables: vec![],
            catalog_status: String::new(),
            search: None,
            connect_error: None,
            show_details: false,
            loading: false,
        };
        sheet.connect(window, cx);
        sheet
    }

    /// Database futures run on Tokio. Each completion updates only its originating worksheet.
    fn job<T: Send + 'static>(
        &self,
        future: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        window: &Window,
        cx: &Context<Self>,
        done: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let task = self.worker.tasks.spawn_on(future, &self.worker.runtime);
        cx.spawn_in(window, async move |this, cx| {
            let reply = task
                .await
                .map_err(anyhow::Error::from)
                .and_then(std::convert::identity);
            let _ = this.update_in(cx, |this, w, cx| {
                done(this, reply, w, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn connect(&mut self, w: &Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.connect_error = None;
        self.show_details = false;
        let reg = self.worker.registry.clone();
        let key = self.connection.clone();
        self.job(
            async move {
                let db = conn::acquire(&reg, &key).await?;
                if let (_, Some(target)) = conn::split_conn(&key) {
                    check_database(target, db.connected_database())?;
                }
                Ok(db)
            },
            w,
            cx,
            |this, result, w, cx| {
                this.loading = false;
                match result {
                    Ok(db) => {
                        this.db = Some(db);
                        cx.emit(WorksheetEvent::Connected);
                        this.load_catalog(None, w, cx);
                    }
                    Err(e) => this.connect_error = Some(whole(&e)),
                }
            },
        );
        cx.notify();
    }

    pub fn database(&self) -> Option<&str> {
        self.db.as_ref()?.connected_database()
    }

    fn toggle_databases(&mut self, w: &Window, cx: &mut Context<Self>) {
        if matches!(self.databases, Some(DatabaseList::Loading)) {
            return;
        }
        if self.databases.take().is_none() {
            let Some(db) = self.db.clone() else { return };
            self.databases = Some(DatabaseList::Loading);
            self.job(
                async move { db.databases().await },
                w,
                cx,
                |this, result, _, _| {
                    this.databases = Some(match result {
                        Ok(names) => DatabaseList::Ready(names),
                        Err(e) => DatabaseList::Failed(whole(&e)),
                    });
                },
            );
        }
        cx.notify();
    }

    fn load_catalog(&mut self, namespace: Option<String>, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        self.search = None;
        if namespace.is_none() {
            self.dismiss_completions(cx);
            self.completion = Some(Session::new(db.clone(), self.worker.clone()));
        }
        self.namespace.clone_from(&namespace);
        self.tables.clear();
        self.loading = true;
        self.catalog_status = "Loading…".into();
        self.job(
            async move {
                if let Some(ns) = namespace {
                    return Ok(visible_tables(db.tables_with_truncation(&ns).await?));
                }
                let names = if db.capabilities().has_schemas {
                    db.schemas()
                        .await?
                        .into_iter()
                        .filter(|s| s.readable)
                        .map(|s| s.name)
                        .collect()
                } else {
                    db.databases().await?
                };
                Ok((names, false))
            },
            w,
            cx,
            |this, result, _, _| {
                this.loading = false;
                this.catalog_status = match result {
                    Ok((names, incomplete)) => {
                        let status = catalog_status(names.len(), incomplete);
                        if this.namespace.is_some() {
                            this.tables = names;
                        } else {
                            this.namespaces = names;
                        }
                        status.into()
                    }
                    Err(e) => whole(&e),
                }
            },
        );
        cx.notify();
    }

    fn select(&mut self, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_completions(cx);
        self.search = None;
        self.active = index;
        self.tab_scroll.scroll_to_item(index);
        if let Some(editor) = self.tabs[index].editor() {
            editor.update(cx, |editor, cx| editor.focus(w, cx));
        }
        cx.notify();
    }

    pub fn dismiss_completions(&self, cx: &mut Context<Self>) {
        if let Some(editor) = self.tabs.get(self.active).and_then(Tab::editor) {
            editor.update(cx, EditorState::dismiss_lsp_overlays);
        }
    }

    pub fn draft_key(&self) -> Option<String> {
        let db = self.db.as_ref()?;
        Some(conn::conn_key(
            conn::split_conn(&self.connection).0,
            Some(&db.target_id()),
        ))
    }

    pub fn drafts(&self, cx: &gpui_kit::App) -> Vec<Draft> {
        self.tabs
            .iter()
            .filter_map(|tab| tab.snapshot(cx))
            .collect()
    }

    fn draft(number: usize, sql: SharedString, w: &mut Window, cx: &mut Context<Self>) -> Tab {
        let tab = Tab::draft(number, sql, w, cx);
        if let Some(editor) = tab.editor() {
            let provider = std::rc::Rc::new(Provider(cx.weak_entity()));
            editor.update(cx, |editor, _| {
                editor.lsp_mut().completion_provider = Some(provider);
            });
            cx.subscribe(editor, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.emit(WorksheetEvent::Edited);
                }
            })
            .detach();
        }
        tab
    }

    pub fn restore(&mut self, drafts: Vec<Draft>, w: &mut Window, cx: &mut Context<Self>) {
        let Some(last) = drafts.last() else { return };
        self.next_number = last.number + 1;
        self.tabs = drafts
            .into_iter()
            .map(|d| Self::draft(d.number, d.sql.into(), w, cx))
            .collect();
        cx.notify();
    }

    fn new_draft(&mut self, sql: SharedString, w: &mut Window, cx: &mut Context<Self>) {
        self.tabs.push(Self::draft(self.next_number, sql, w, cx));
        cx.emit(WorksheetEvent::Edited);
        self.next_number += 1;
        self.select(self.tabs.len() - 1, w, cx);
    }

    pub fn has_drafts(&self, cx: &gpui_kit::App) -> bool {
        self.tabs.iter().any(|tab| tab.has_draft(cx))
    }

    fn close(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let tab = &self.tabs[self.active];
        if let Some(editor) = tab.editor()
            && tab.has_draft(cx)
        {
            let id = editor.entity_id();
            let this = cx.weak_entity();
            confirm(
                w,
                cx,
                format!("Discard {}?", tab.title),
                "Closing this worksheet discards its SQL and results.",
                "Discard",
                true,
                move |w, cx| {
                    let _ = this.update(cx, |this, cx| {
                        if this.tabs[this.active]
                            .editor()
                            .is_some_and(|e| e.entity_id() == id)
                        {
                            this.remove_active(w, cx);
                        }
                    });
                },
            );
        } else {
            self.remove_active(w, cx);
        }
    }

    fn remove_active(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.remove(self.active).is_preview() {
            cx.emit(WorksheetEvent::ClosedDraft);
        }
        if self.tabs.is_empty() {
            self.new_draft(SharedString::default(), w, cx);
        } else {
            self.select(self.active.min(self.tabs.len() - 1), w, cx);
        }
    }

    fn preview(&mut self, ns: String, name: String, w: &mut Window, cx: &mut Context<Self>) {
        let index = Tab::open_preview(&mut self.tabs, format!("Preview · {ns}.{name}"));
        self.select(index, w, cx);
        self.load_page(TablePage::new(ns, name), w, cx);
    }

    pub(super) fn sort_preview(
        &mut self,
        id: EntityId,
        name: &str,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((current, page)) = self.tabs[self.active].page(cx)
            && current == id
        {
            self.load_page(page.sorted(name), w, cx);
        }
    }

    fn load_page(&mut self, mut page: TablePage, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        let cancel = self.worker.stop.child_token();
        let Some(id) = self.tabs[self.active].start_page(cancel.clone()) else {
            return;
        };
        self.job(
            async move {
                let (sql, result) = page
                    .fetch(&db, &id.to_string(), &cancel, QUERY_TIMEOUT)
                    .await?;
                Ok(PageReply { page, sql, result })
            },
            w,
            cx,
            move |this, reply, w, cx| {
                Tab::finish_page(&mut this.tabs, id, reply, |data, page| {
                    Self::table(Grid::preview(data, page, cx.weak_entity()), w, cx)
                });
            },
        );
        cx.notify();
    }

    fn table(grid: Grid, w: &mut Window, cx: &mut Context<Self>) -> Entity<TableState<Grid>> {
        let local = grid.page().is_none();
        let table = cx.new(|cx| {
            TableState::new(grid, w, cx)
                .row_selectable(false)
                .col_selectable(false)
        });
        if local {
            cx.observe(&table, |_, _, cx| cx.notify()).detach();
        }
        table
    }

    fn run_editor(&mut self, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        let cancel = self.worker.stop.child_token();
        if self.search.is_some() {
            return;
        }
        let Some((id, sql)) = self.tabs[self.active].start_query(cancel.clone(), db.backend(), cx)
        else {
            cx.notify();
            return;
        };
        self.job(
            async move {
                db.query_cancellable(&sql, &id.to_string(), &cancel, QUERY_TIMEOUT)
                    .await
            },
            w,
            cx,
            move |this, result, w, cx| {
                Tab::finish_query(&mut this.tabs, id, result, |data| {
                    Self::table(Grid::new(data), w, cx)
                });
            },
        );
        cx.notify();
    }

    fn copy(&self, row: bool, cx: &mut Context<Self>) {
        if let Some(text) = self.tabs[self.active]
            .shown
            .table
            .as_ref()
            .and_then(|t| t.read(cx).delegate().copy(row))
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn connection_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = div()
            .w_full()
            .max_w(px(500.))
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .p_5()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.connection.clone()),
            );
        if let Some(details) = &self.connect_error {
            let (title, hint) = connection_message(details);
            panel = panel
                .child(
                    div()
                        .id("connection-error")
                        .role(gpui_kit::Role::Alert)
                        .aria_label(format!("{}. {title}. {hint}", self.connection))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::TriangleAlert).text_color(cx.theme().warning))
                        .child(div().text_xl().font_semibold().child(title)),
                )
                .child(div().text_sm().child(hint))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("retry")
                                .primary()
                                .label("Retry connection")
                                .on_click(cx.listener(|this, _, w, cx| this.connect(w, cx))),
                        )
                        .child(
                            Button::new("details")
                                .ghost()
                                .label(if self.show_details {
                                    "Hide details"
                                } else {
                                    "Show details"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_details = !this.show_details;
                                    cx.notify();
                                })),
                        ),
                )
                .when(conn::split_conn(&self.connection).1.is_some(), |d| {
                    d.child(
                        Button::new("return-default")
                            .ghost()
                            .label("Back to default database")
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(WorksheetEvent::SelectDatabase(None));
                            })),
                    )
                })
                .when(self.show_details, |d| {
                    d.child(Self::error_details(details, cx))
                });
        } else {
            panel = panel.child(
                div()
                    .id("connecting")
                    .role(gpui_kit::Role::Status)
                    .aria_label("Connecting")
                    .child("Connecting…"),
            );
        }
        div()
            .id("connection-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .min_h_full()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(panel),
            )
    }

    fn error_details(details: &str, cx: &Context<Self>) -> impl IntoElement {
        let text = gpui_kit::SharedString::from(details.to_owned());
        div()
            .border_t_1()
            .border_color(cx.theme().border)
            .pt_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .id("error-detail")
                    .role(gpui_kit::Role::Label)
                    .aria_label(text.clone())
                    .text_sm()
                    .child(text.clone()),
            )
            .child(
                Button::new("copy-error")
                    .ghost()
                    .compact()
                    .label("Copy details")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                    }),
            )
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        let busy = tab.busy();
        let mode = if tab.is_preview() {
            "Read-only table preview"
        } else {
            "Read-only worksheet"
        };
        let (profile, _) = conn::split_conn(&self.connection);
        let title = self.database().map_or_else(
            || profile.to_owned(),
            |database| format!("{profile} / {database}"),
        );
        div()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_3()
            .gap_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .id("worksheet-title")
                    .role(gpui_kit::Role::Label)
                    .aria_label(format!("{title}, {mode}"))
                    .child(Icon::new(IconName::SquareTerminal).text_color(cx.theme().primary))
                    .child(
                        div()
                            .min_w_0()
                            .child(div().truncate().text_lg().font_semibold().child(title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(mode),
                            ),
                    ),
            )
            .child(
                Button::new("find-table")
                    .ghost()
                    .label("Find table  ⌘P")
                    .on_click(cx.listener(|this, _, w, cx| this.find_table(w, cx))),
            )
            .child(if busy {
                Button::new("cancel")
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tabs[this.active].cancel();
                        cx.notify();
                    }))
            } else if tab.is_preview() {
                let sql = tab.shown.sql.clone();
                Button::new("edit-preview")
                    .primary()
                    .label("Edit in worksheet")
                    .disabled(
                        sql.is_empty()
                            || tab.page(cx).is_some_and(|(_, p)| {
                                p.filter_bindings().is_some_and(|b| !b.is_empty())
                            }),
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.new_draft(sql.clone(), w, cx);
                    }))
            } else {
                Button::new("run")
                    .primary()
                    .icon(IconName::Play)
                    .label("Run  ⌘↵")
                    .tooltip("Run the selected statement or the statement at the cursor")
                    .disabled(self.db.is_none())
                    .on_click(cx.listener(|this, _, w, cx| this.run_editor(w, cx)))
            })
    }

    fn catalog_navigation(&self, cx: &mut Context<Self>) -> Button {
        if let Some(ns) = &self.namespace {
            Button::new("back")
                .ghost()
                .icon(IconName::ChevronLeft)
                .compact()
                .max_w(px(140.))
                .overflow_hidden()
                .label(ns.clone())
                .accessibility_label(format!("Back to catalog from {ns}"))
                .tooltip("Back to catalog")
                .disabled(self.loading)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.namespace = None;
                    this.tables.clear();
                    this.catalog_status.clear();
                    cx.notify();
                }))
        } else {
            Button::new("reload")
                .ghost()
                .compact()
                .accessibility_label("Reload catalog")
                .icon(IconName::RefreshCw)
                .tooltip("Reload catalog")
                .disabled(self.loading)
                .on_click(cx.listener(|this, _, w, cx| {
                    this.load_catalog(None, w, cx);
                }))
        }
    }

    fn catalog_entries(&self) -> &[String] {
        match &self.databases {
            Some(DatabaseList::Ready(names)) => names,
            Some(_) => &[],
            None if self.namespace.is_some() => &self.tables,
            None => &self.namespaces,
        }
    }

    fn catalog(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let choosing = self.databases.is_some();
        let status = match &self.databases {
            Some(DatabaseList::Loading) => "Loading databases…",
            Some(DatabaseList::Failed(error)) => error,
            Some(DatabaseList::Ready(names)) if names.is_empty() => "No visible databases",
            Some(DatabaseList::Ready(_)) => "",
            None => &self.catalog_status,
        };
        div()
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl_4()
                    .pr_2()
                    .py_2()
                    .child(div().text_sm().font_semibold().child(if choosing {
                        "Databases"
                    } else {
                        "Catalog"
                    }))
                    .when(!choosing, |d| d.child(self.catalog_navigation(cx))),
            )
            .when_some(self.database(), |d, database| {
                d.child(
                    div().px_2().pb_1().child(
                        Button::new("switch-database")
                            .ghost()
                            .w_full()
                            .icon(IconName::HardDrive)
                            .accessibility_label(format!("Switch database · {database}"))
                            .tooltip(format!("Switch database · {database}"))
                            .child(div().flex_1().truncate().child(database.to_owned()))
                            .child(Icon::new(if choosing {
                                IconName::ChevronLeft
                            } else {
                                IconName::ChevronDown
                            }))
                            .disabled(matches!(self.databases, Some(DatabaseList::Loading)))
                            .on_click(cx.listener(|this, _, w, cx| this.toggle_databases(w, cx))),
                    ),
                )
            })
            .when(!status.is_empty(), |d| {
                d.child(
                    div()
                        .px_3()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(status.to_owned()),
                )
            })
            .child(self.catalog_list(cx))
    }

    fn catalog_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let choosing = self.databases.is_some();
        uniform_list(
            if choosing {
                "database-entries"
            } else {
                "catalog-entries"
            },
            self.catalog_entries().len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                let choosing = this.databases.is_some();
                let tables = !choosing && this.namespace.is_some();
                let names = this.catalog_entries();
                range
                    .filter_map(|i| {
                        names.get(i).map(|name| {
                            let name = name.clone();
                            Button::new(("entry", i))
                                .ghost()
                                .w_full()
                                .accessibility_label(name.clone())
                                .tooltip(name.clone())
                                .when(choosing && this.database() == Some(&name), |b| {
                                    b.bg(cx.theme().list_active)
                                })
                                .icon(if choosing {
                                    IconName::HardDrive
                                } else if tables {
                                    IconName::Frame
                                } else {
                                    IconName::FolderClosed
                                })
                                .child(div().flex_1().truncate().child(name.clone()))
                                .disabled(!choosing && this.loading)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if choosing {
                                        this.databases = None;
                                        cx.emit(WorksheetEvent::SelectDatabase(Some(name.clone())));
                                        cx.notify();
                                    } else if let Some(ns) = &this.namespace {
                                        this.preview(ns.clone(), name.clone(), w, cx);
                                    } else {
                                        this.load_catalog(Some(name.clone()), w, cx);
                                    }
                                }))
                        })
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .px_2()
    }
}

fn check_database(target: &str, connected: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        connected == Some(target),
        "PostgreSQL connected to a different database than requested"
    );
    Ok(())
}

fn connection_message(details: &str) -> (&'static str, &'static str) {
    // Drivers can flatten transport errors while scrubbing credentials.
    let message = details.to_ascii_lowercase();
    if message.contains("secret command failed (exit status: 127)") {
        (
            "Check the credential helper",
            "A command may be missing. Check the helper and its dependencies, or use an absolute path in the profile.",
        )
    } else if message.contains("connection refused") {
        (
            "Connection refused",
            "Check that the database is running and the profile points to the right host and port.",
        )
    } else if message.contains("timed out") || message.contains("timeout") {
        (
            "Connection timed out",
            "Check your network and whether the database is reachable, then retry.",
        )
    } else {
        (
            "Couldn’t open connection",
            "Open the details to see why this profile could not connect.",
        )
    }
}

fn visible_tables((tables, incomplete): (Vec<Relation>, bool)) -> (Vec<String>, bool) {
    let names = tables
        .into_iter()
        .filter(|t| t.readable)
        .map(|t| t.name)
        .collect();
    (names, incomplete)
}

fn catalog_status(count: usize, incomplete: bool) -> &'static str {
    if incomplete {
        "Partial table list"
    } else if count == 0 {
        "No visible entries"
    } else {
        ""
    }
}

impl Render for Worksheet {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.db.is_none() {
            return self.connection_view(cx).into_any_element();
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("AditWorksheet")
            .on_action(cx.listener(|this, _: &RunSql, w, cx| this.run_editor(w, cx)))
            .on_action(cx.listener(|this, _: &NewWorksheet, w, cx| {
                this.new_draft(SharedString::default(), w, cx);
            }))
            .on_action(
                cx.listener(|this, _: &super::desktop::FindTable, w, cx| this.find_table(w, cx)),
            )
            .child(self.toolbar(cx))
            .when_some(self.search.as_ref(), |d, picker| d.child(picker.view(cx)))
            .child(self.tab_bar(cx))
            .child(div().min_h_0().flex_1().child(
                if let Some(editor) = self.tabs[self.active].editor() {
                    v_resizable("worksheet-panes")
                        .child(
                            resizable_panel()
                                .size(px(250.))
                                .size_range(px(80.)..gpui_kit::Pixels::MAX)
                                .child(
                                    Editor::new(editor)
                                        .aria_label("SQL worksheet")
                                        .h_full()
                                        .appearance(false),
                                ),
                        )
                        .child(
                            resizable_panel()
                                .size_range(px(100.)..gpui_kit::Pixels::MAX)
                                .child(self.results(cx)),
                        )
                        .into_any_element()
                } else {
                    self.results(cx).into_any_element()
                },
            ))
            .into_any_element()
    }
}

impl Worksheet {
    fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        TabBar::new("worksheets")
            .underline()
            .menu(true)
            .max_width(px(220.))
            .track_scroll(&self.tab_scroll)
            .selected_index(self.active)
            .children(self.tabs.iter().map(|tab| {
                let label = if tab.busy() {
                    format!("{} …", tab.title)
                } else {
                    tab.title.clone()
                };
                TabItem::new().label(label)
            }))
            .on_click(cx.listener(|this, &index, w, cx| this.select(index, w, cx)))
            .suffix(
                div()
                    .flex()
                    .items_center()
                    .child(
                        Button::new("new-worksheet")
                            .ghost()
                            .compact()
                            .icon(IconName::Plus)
                            .tooltip("New worksheet  ⌘T")
                            .accessibility_label("New worksheet")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.new_draft(SharedString::default(), w, cx);
                            })),
                    )
                    .child(
                        Button::new("close-tab")
                            .ghost()
                            .compact()
                            .icon(IconName::Close)
                            .tooltip("Close active tab")
                            .accessibility_label("Close active tab")
                            .on_click(cx.listener(|this, _, w, cx| this.close(w, cx))),
                    ),
            )
    }

    fn result_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(40.))
            .px_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(Icon::new(IconName::Frame).text_color(cx.theme().muted_foreground))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_semibold()
                    .child(if tab.is_preview() {
                        tab.title.clone()
                    } else {
                        "Query results".into()
                    }),
            )
            .when(!tab.shown.sql.is_empty(), |d| {
                let sql = tab.shown.sql.clone();
                d.child(
                    Button::new("copy-sql")
                        .ghost()
                        .compact()
                        .label(
                            if tab.page(cx).is_some_and(|(_, p)| {
                                p.filter_bindings().is_some_and(|b| !b.is_empty())
                            }) {
                                "Copy SQL (placeholders)"
                            } else {
                                "Copy SQL"
                            },
                        )
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(sql.to_string()));
                        }),
                )
            })
            .when(tab.shown.table.is_some(), |d| {
                d.child(
                    Button::new("copy")
                        .ghost()
                        .compact()
                        .label("Copy cells")
                        .on_click(cx.listener(|this, _, _, cx| this.copy(false, cx))),
                )
                .child(
                    Button::new("copy-row")
                        .ghost()
                        .compact()
                        .label("Copy row")
                        .on_click(cx.listener(|this, _, _, cx| this.copy(true, cx))),
                )
            })
    }

    fn filter_preview(&mut self, id: EntityId, w: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active];
        let (Some(db), Some(table)) = (&self.db, &tab.shown.table) else {
            return;
        };
        if table.entity_id() != id || tab.busy() {
            return;
        }
        let result = table.read(cx).delegate().filtered(db);
        match result {
            Ok(page) => self.load_page(page, w, cx),
            Err(e) => {
                tab.notice = whole(&e);
                cx.notify();
            }
        }
    }

    fn pager(&self, id: EntityId, page: &TablePage, cx: &Context<Self>) -> impl IntoElement {
        let busy = self.tabs[self.active].busy();
        let button = |label: &'static str, target: Option<TablePage>| {
            Button::new(label)
                .compact()
                .label(label)
                .disabled(busy || target.is_none())
                .on_click(cx.listener(move |this, _, w, cx| {
                    if let Some(page) = &target
                        && this.tabs[this.active]
                            .page(cx)
                            .is_some_and(|(current, _)| current == id)
                    {
                        this.load_page(page.clone(), w, cx);
                    }
                }))
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_1()
            .text_sm()
            .child(button("Previous", page.previous()))
            .child(
                div()
                    .id("page-range")
                    .role(gpui_kit::Role::Label)
                    .aria_label(page.range())
                    .child(page.range()),
            )
            .child(button("Next", page.next()))
            .when(self.database().is_some(), |d| {
                d.child(
                    Button::new("filter-cell")
                        .label("Filter by cell")
                        .compact()
                        .disabled(busy)
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.filter_preview(id, w, cx)),
                        ),
                )
            })
            .when_some(page.filter_bindings(), |d, bindings| {
                d.child(button("Clear filter", Some(page.cleared()))).when(
                    !bindings.is_empty(),
                    |d| {
                        d.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(bindings.to_owned()),
                        )
                    },
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .id("order-hint")
                    .role(gpui_kit::Role::Label)
                    .aria_label(page.hint())
                    .child(page.hint()),
            )
    }

    fn local_navigation(table: &Entity<TableState<Grid>>, cx: &Context<Self>) -> impl IntoElement {
        let state = table.read(cx);
        let count = state.delegate().rows_count(cx);
        let rows = state.visible_range().rows();
        let button = |label: &'static str, target: usize, disabled: bool| {
            let table = table.clone();
            Button::new(label)
                .compact()
                .label(label)
                .disabled(disabled)
                .on_click(move |_, _, cx| table.update(cx, |t, cx| t.scroll_to_row(target, cx)))
        };
        let range = format!("Rows {}–{} of {count} retained", rows.start + 1, rows.end);
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_1()
            .text_sm()
            .when(!rows.is_empty(), |d| {
                d.child(button(
                    "−200",
                    rows.start.saturating_sub(200),
                    rows.start == 0,
                ))
                .child(
                    div()
                        .id("local-range")
                        .role(gpui_kit::Role::Label)
                        .aria_label(range.clone())
                        .child(range),
                )
                .child(button(
                    "+200",
                    (rows.start + 200).min(count.saturating_sub(1)),
                    rows.end >= count,
                ))
            })
    }

    fn results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("AditGrid")
            .on_action(cx.listener(|this, _: &CopyCells, _, cx| this.copy(false, cx)))
            .child(self.result_bar(cx))
            .when(!tab.shown.sql.is_empty(), |d| {
                d.child(
                    div()
                        .id("executed-sql")
                        .role(gpui_kit::Role::Label)
                        .aria_label(tab.shown.sql.clone())
                        .max_h(px(82.))
                        .overflow_y_scroll()
                        .px_4()
                        .py_1()
                        .text_sm()
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(tab.shown.sql.clone()),
                )
            })
            .when_some(tab.shown.table.as_ref(), |d, table| {
                if let Some((id, page)) = tab.page(cx) {
                    d.child(self.pager(id, page, cx))
                } else {
                    d.child(Self::local_navigation(table, cx))
                }
            })
            .when(!tab.notice.is_empty(), |d| {
                d.child(
                    div()
                        .id("query-notice")
                        .role(gpui_kit::Role::Status)
                        .aria_label(tab.notice.clone())
                        .px_4()
                        .py_1()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child(tab.notice.clone()),
                )
            })
            .when(!tab.shown.status.is_empty(), |d| {
                d.child(
                    div()
                        .id("query-status")
                        .role(gpui_kit::Role::Status)
                        .aria_label(tab.shown.status.clone())
                        .px_4()
                        .py_1()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .child(tab.shown.status.clone()),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .when_some(tab.shown.table.as_ref(), |d, t| {
                        d.child(DataTable::new(t).bordered(false))
                    })
                    .when(
                        tab.shown.table.is_none()
                            && tab.shown.status.is_empty()
                            && tab.notice.is_empty(),
                        |d| {
                            d.flex()
                                .items_center()
                                .justify_center()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("Run a query or select a table to preview rows.")
                        },
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{catalog_status, check_database, connection_message, visible_tables};
    use adit::db::{ROW_CAP, Relation};

    #[test]
    fn an_explicit_database_must_match_the_server_reply() {
        assert!(check_database("one", Some("one")).is_ok());
        assert!(check_database("one", Some("two")).is_err());
        assert!(check_database("one", None).is_err());
    }

    #[test]
    fn table_notice_survives_access_filtering_until_a_complete_reply() {
        let mut hidden = Relation::table("private");
        hidden.readable = false;
        let (names, partial) =
            visible_tables((vec![hidden.clone(), Relation::table("orders")], true));
        assert_eq!(names, ["orders"]);
        assert_eq!(catalog_status(names.len(), partial), "Partial table list");
        let (names, partial) = visible_tables((vec![hidden], true));
        assert_eq!(catalog_status(names.len(), partial), "Partial table list");
        assert_eq!(catalog_status(0, false), "No visible entries");
        assert_eq!(catalog_status(ROW_CAP, false), "");
        assert_eq!(catalog_status(ROW_CAP, true), "Partial table list");
    }

    #[test]
    fn connection_summary_handles_wrapped_and_unknown_errors() {
        assert_eq!(
            connection_message("resolving url_command: secret command failed (exit status: 127)").0,
            "Check the credential helper"
        );
        assert_eq!(
            connection_message(
                "checking readonly: tcp connect error: Connection refused (os error 61)"
            )
            .0,
            "Connection refused"
        );
        assert_eq!(
            connection_message("connection attempt timed out").0,
            "Connection timed out"
        );
        assert_eq!(
            connection_message("secret helper failed").0,
            "Couldn’t open connection"
        );
    }
}
