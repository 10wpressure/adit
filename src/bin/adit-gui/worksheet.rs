use super::{
    desktop::{CopyCells, NewWorksheet, RunSql, Worker, confirm_discard},
    grid::Grid,
    tabs::Tab,
};
use adit::{
    conn,
    db::{Db, QUERY_TIMEOUT, QueryResult, Relation, TablePage},
    ui,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, StyledExt as _,
    button::{Button, ButtonVariants as _},
    input::Editor,
    resizable::{resizable_panel, v_resizable},
    tab::{Tab as TabItem, TabBar},
    table::{DataTable, TableState},
};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, EntityId, IntoElement, Render, ScrollHandle,
    SharedString, Window, div, prelude::*, px, uniform_list,
};
use std::{future::Future, ops::Range, sync::Arc, time::Instant};

pub(super) struct Worksheet {
    profile: String,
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
    pub fn new(profile: &str, worker: Worker, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut sheet = Self {
            profile: profile.to_owned(),
            worker,
            db: None,
            tabs: vec![Tab::draft(1, SharedString::default(), window, cx)],
            active: 0,
            next_number: 2,
            tab_scroll: ScrollHandle::new(),
            namespace: None,
            namespaces: vec![],
            tables: vec![],
            catalog_status: String::new(),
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
        let profile = self.profile.clone();
        self.job(
            async move { conn::acquire(&reg, &profile).await },
            w,
            cx,
            |this, result, w, cx| {
                this.loading = false;
                match result {
                    Ok(db) => {
                        this.db = Some(db);
                        this.load_catalog(None, w, cx);
                    }
                    Err(e) => this.connect_error = Some(ui::whole(&e)),
                }
            },
        );
        cx.notify();
    }

    fn load_catalog(&mut self, namespace: Option<String>, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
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
                    Err(e) => ui::whole(&e),
                }
            },
        );
        cx.notify();
    }

    fn select(&mut self, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        self.active = index;
        self.tab_scroll.scroll_to_item(index);
        if let Some(editor) = &self.tabs[index].editor {
            editor.update(cx, |editor, cx| editor.focus(w, cx));
        }
        cx.notify();
    }

    fn new_draft(&mut self, sql: SharedString, w: &mut Window, cx: &mut Context<Self>) {
        self.tabs.push(Tab::draft(self.next_number, sql, w, cx));
        self.next_number += 1;
        self.select(self.tabs.len() - 1, w, cx);
    }

    pub fn has_drafts(&self, cx: &gpui_kit::App) -> bool {
        self.tabs.iter().any(|tab| tab.has_draft(cx))
    }

    fn close(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let tab = &self.tabs[self.active];
        if let Some(editor) = &tab.editor
            && tab.has_draft(cx)
        {
            let id = editor.entity_id();
            let this = cx.weak_entity();
            confirm_discard(
                w,
                cx,
                format!("Discard {}?", tab.title),
                "Closing this worksheet discards its SQL and results.",
                "Discard",
                move |w, cx| {
                    let _ = this.update(cx, |this, cx| {
                        if this.tabs[this.active]
                            .editor
                            .as_ref()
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
        self.tabs.remove(self.active);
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
        let Some(table) = &self.tabs[self.active].table else {
            return;
        };
        if table.entity_id() == id
            && let Some(page) = table.read(cx).delegate().page()
        {
            self.load_page(page.sorted(name), w, cx);
        }
    }

    fn load_page(&mut self, mut page: TablePage, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        let tab = &mut self.tabs[self.active];
        if tab.running.is_some() || tab.editor.is_some() {
            return;
        }
        let cancel = self.worker.stop.child_token();
        let id = tab.begin(cancel.clone());
        let requested = cancel.clone();
        let started = Instant::now();
        self.job(
            async move {
                let sql = page.sql(&db, &cancel).await?;
                let result = db
                    .query_cancellable(&sql, &id.to_string(), &cancel, QUERY_TIMEOUT)
                    .await;
                Ok((page, sql, result))
            },
            w,
            cx,
            move |this, result, w, cx| {
                let Some(tab) = Tab::finish(&mut this.tabs, id) else {
                    return;
                };
                let result = result.and_then(|(mut page, sql, result)| {
                    if tab.table.is_none() {
                        tab.sql = sql.clone().into();
                    }
                    let mut data = result?;
                    if let Some(reason) = &data.cancel_error {
                        anyhow::bail!("Cancellation unconfirmed · {reason}");
                    }
                    anyhow::ensure!(
                        !data.cancelled && !requested.is_cancelled(),
                        "Preview cancelled"
                    );
                    page.retain_visible(&mut data);
                    tab.sql = sql.into();
                    tab.status = result_status(&data, started);
                    let grid = Grid::preview(data, page, cx.weak_entity());
                    tab.table = Some(Self::table(grid, w, cx));
                    Ok(())
                });
                if let Err(e) = result {
                    tab.notice = if tab.table.is_some() {
                        format!("Showing previous result · {}", ui::whole(&e))
                    } else {
                        ui::whole(&e)
                    };
                }
            },
        );
        cx.notify();
    }

    fn table(grid: Grid, w: &mut Window, cx: &mut Context<Self>) -> Entity<TableState<Grid>> {
        cx.new(|cx| {
            TableState::new(grid, w, cx)
                .row_selectable(false)
                .col_selectable(false)
        })
    }

    fn run_editor(&mut self, w: &Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.tabs[self.active].editor else {
            return;
        };
        let editor = editor.read(cx);
        let selected = editor.selected_value();
        let sql = if selected.is_empty() {
            editor.value()
        } else {
            selected
        };
        self.query(sql, w, cx);
    }

    fn query(&mut self, sql: SharedString, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        let tab = &mut self.tabs[self.active];
        if tab.running.is_some() || sql.trim().is_empty() {
            return;
        }
        let cancel = self.worker.stop.child_token();
        let id = tab.start(sql.clone(), cancel.clone());
        let started = Instant::now();
        self.job(
            async move {
                db.query_cancellable(&sql, &id.to_string(), &cancel, QUERY_TIMEOUT)
                    .await
            },
            w,
            cx,
            move |this, result, w, cx| {
                let Some(tab) = Tab::finish(&mut this.tabs, id) else {
                    return;
                };
                match result {
                    Ok(data) => {
                        tab.status = result_status(&data, started);
                        tab.table = Some(Self::table(Grid::new(data), w, cx));
                    }
                    Err(e) => tab.status = ui::whole(&e),
                }
            },
        );
        cx.notify();
    }

    fn copy(&self, row: bool, cx: &mut Context<Self>) {
        if let Some(text) = self.tabs[self.active]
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
                    .child(self.profile.clone()),
            );
        if let Some(details) = &self.connect_error {
            let (title, hint) = connection_message(details);
            panel = panel
                .child(
                    div()
                        .id("connection-error")
                        .role(gpui_kit::Role::Alert)
                        .aria_label(format!("{}. {title}. {hint}", self.profile))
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
        let busy = tab.running.is_some();
        let mode = if tab.editor.is_some() {
            "Read-only worksheet"
        } else {
            "Read-only table preview"
        };
        let title = self
            .db
            .as_ref()
            .and_then(|d| d.connected_database())
            .map_or_else(
                || self.profile.clone(),
                |database| format!("{} / {database}", self.profile),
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
            .child(if busy {
                Button::new("cancel")
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let tab = &mut this.tabs[this.active];
                        if let Some((_, token)) = &tab.running {
                            token.cancel();
                            tab.notice = "Cancelling…".into();
                            cx.notify();
                        }
                    }))
            } else if tab.editor.is_none() {
                Button::new("edit-preview")
                    .primary()
                    .label("Edit in worksheet")
                    .disabled(tab.sql.is_empty())
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.new_draft(this.tabs[this.active].sql.clone(), w, cx);
                    }))
            } else {
                Button::new("run")
                    .primary()
                    .icon(IconName::Play)
                    .label("Run  ⌘↵")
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

    fn catalog(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = if self.namespace.is_some() {
            self.tables.len()
        } else {
            self.namespaces.len()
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
                    .child(div().text_sm().font_semibold().child("Catalog"))
                    .child(self.catalog_navigation(cx)),
            )
            .when(!self.catalog_status.is_empty(), |d| {
                d.child(
                    div()
                        .px_3()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.catalog_status.clone()),
                )
            })
            .child(
                uniform_list(
                    "catalog-entries",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        let tables = this.namespace.is_some();
                        let names = if tables {
                            &this.tables
                        } else {
                            &this.namespaces
                        };
                        range
                            .filter_map(|i| {
                                names.get(i).map(|name| {
                                    let name = name.clone();
                                    Button::new(("entry", i))
                                        .ghost()
                                        .w_full()
                                        .accessibility_label(name.clone())
                                        .tooltip(name.clone())
                                        .icon(if tables {
                                            IconName::Frame
                                        } else {
                                            IconName::FolderClosed
                                        })
                                        .child(div().flex_1().truncate().child(name.clone()))
                                        .disabled(this.loading)
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            if let Some(ns) = &this.namespace {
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
                .px_2(),
            )
    }
}

fn connection_message(details: &str) -> (&'static str, &'static str) {
    // Drivers can flatten transport errors while scrubbing credentials.
    let message = details.to_ascii_lowercase();
    if message.contains("connection refused") {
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

fn result_status(data: &QueryResult, started: Instant) -> String {
    let count = data.rows.len();
    let unit = if count == 1 { "row" } else { "rows" };
    let mut notes = vec![format!(
        "{count} {unit} · {} ms",
        started.elapsed().as_millis()
    )];
    notes.extend(ui::csv::caveats(data));
    if let Some(reason) = &data.cancel_error {
        notes.push(format!("Cancellation unconfirmed · {reason}"));
    }
    notes.join("  ·  ")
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
            .child(self.toolbar(cx))
            .child(self.tab_bar(cx))
            .child(div().min_h_0().flex_1().child(
                if let Some(editor) = &self.tabs[self.active].editor {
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
                let label = if tab.running.is_some() {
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
                    .child(if tab.editor.is_none() {
                        tab.title.clone()
                    } else {
                        "Query results".into()
                    }),
            )
            .when(!tab.sql.is_empty(), |d| {
                let sql = tab.sql.clone();
                d.child(
                    Button::new("copy-sql")
                        .ghost()
                        .compact()
                        .label("Copy SQL")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(sql.to_string()));
                        }),
                )
            })
            .when(tab.table.is_some(), |d| {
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

    fn pager(&self, page: &TablePage, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.tabs[self.active].running.is_some();
        let button = |label: &'static str, target: Option<TablePage>| {
            Button::new(label)
                .compact()
                .label(label)
                .disabled(busy || target.is_none())
                .on_click(cx.listener(move |this, _, w, cx| {
                    if let Some(page) = &target {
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

    fn results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        let page = tab
            .table
            .as_ref()
            .and_then(|t| t.read(cx).delegate().page())
            .cloned();
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("AditGrid")
            .on_action(cx.listener(|this, _: &CopyCells, _, cx| this.copy(false, cx)))
            .child(self.result_bar(cx))
            .when(!tab.sql.is_empty(), |d| {
                d.child(
                    div()
                        .id("executed-sql")
                        .role(gpui_kit::Role::Label)
                        .aria_label(tab.sql.clone())
                        .max_h(px(82.))
                        .overflow_y_scroll()
                        .px_4()
                        .py_1()
                        .text_sm()
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(tab.sql.clone()),
                )
            })
            .when_some(page, |d, page| d.child(self.pager(&page, cx)))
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
            .when(!tab.status.is_empty(), |d| {
                d.child(
                    div()
                        .id("query-status")
                        .role(gpui_kit::Role::Status)
                        .aria_label(tab.status.clone())
                        .px_4()
                        .py_1()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .child(tab.status.clone()),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .when_some(tab.table.as_ref(), |d, t| {
                        d.child(DataTable::new(t).bordered(false))
                    })
                    .when(
                        tab.table.is_none() && tab.status.is_empty() && tab.notice.is_empty(),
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
    use super::{catalog_status, connection_message, visible_tables};
    use adit::db::{ROW_CAP, Relation};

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
