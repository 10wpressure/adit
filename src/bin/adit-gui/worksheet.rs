use super::{
    desktop::{CopyCells, RunSql, Worker},
    grid::Grid,
};
use adit::{
    conn,
    db::{Db, QUERY_TIMEOUT, QueryResult, ROW_CAP},
    ui,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState},
    table::{DataTable, TableState},
};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, IntoElement, Render, Window, div, prelude::*,
    px, uniform_list,
};
use std::{future::Future, ops::Range, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

pub(super) struct Worksheet {
    profile: String,
    worker: Worker,
    db: Option<Arc<Db>>,
    editor: Entity<EditorState>,
    table: Option<Entity<TableState<Grid>>>,
    running: Option<CancellationToken>,
    status: String,
    origin: String,
    namespace: Option<String>,
    namespaces: Vec<String>,
    tables: Vec<String>,
    catalog_status: String,
    loading: bool,
}

impl Worksheet {
    pub fn new(profile: &str, worker: Worker, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
        });
        let mut sheet = Self {
            profile: profile.to_owned(),
            worker,
            db: None,
            editor,
            table: None,
            running: None,
            status: String::new(),
            origin: "Results".into(),
            namespace: None,
            namespaces: vec![],
            tables: vec![],
            catalog_status: String::new(),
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
        self.catalog_status = "Connecting…".into();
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
                    Err(e) => this.catalog_status = ui::whole(&e),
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
                    Ok(db
                        .tables(&ns)
                        .await?
                        .into_iter()
                        .filter(|t| t.readable)
                        .map(|t| t.name)
                        .collect())
                } else if db.capabilities().has_schemas {
                    Ok(db
                        .schemas()
                        .await?
                        .into_iter()
                        .filter(|s| s.readable)
                        .map(|s| s.name)
                        .collect())
                } else {
                    db.databases().await
                }
            },
            w,
            cx,
            |this, result, _, _| {
                this.loading = false;
                this.catalog_status = match result {
                    Ok(names) => {
                        let count = names.len();
                        if this.namespace.is_some() {
                            this.tables = names;
                        } else {
                            this.namespaces = names;
                        }
                        if count == 0 {
                            "No visible entries".into()
                        } else if count >= ROW_CAP {
                            format!("Showing the first {count} entries")
                        } else {
                            String::new()
                        }
                    }
                    Err(e) => ui::whole(&e),
                }
            },
        );
        cx.notify();
    }

    fn run_editor(&mut self, w: &Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let selected = editor.selected_text().to_string();
        let sql = if selected.is_empty() {
            editor.value().to_string()
        } else {
            selected
        };
        self.query(sql, "Query results".into(), w, cx);
    }

    fn query(&mut self, sql: String, origin: String, w: &Window, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        if self.running.is_some() || sql.trim().is_empty() {
            return;
        }
        self.table = None;
        self.origin = origin;
        self.status = "Running…".into();
        let cancel = self.worker.stop.child_token();
        self.running = Some(cancel.clone());
        let started = Instant::now();
        self.job(
            async move {
                let id = uuid::Uuid::new_v4().to_string();
                db.query_cancellable(&sql, &id, &cancel, QUERY_TIMEOUT)
                    .await
            },
            w,
            cx,
            move |this, result, w, cx| {
                this.running = None;
                match result {
                    Ok(data) => {
                        this.status = result_status(&data, started);
                        this.table = Some(cx.new(|cx| {
                            TableState::new(Grid::new(data), w, cx)
                                .row_selectable(false)
                                .col_selectable(false)
                        }));
                    }
                    Err(e) => this.status = ui::whole(&e),
                }
            },
        );
        cx.notify();
    }

    fn copy(&self, row: bool, cx: &mut Context<Self>) {
        if let Some(text) = self
            .table
            .as_ref()
            .and_then(|t| t.read(cx).delegate().copy(row))
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some();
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
            .px_3()
            .py_2()
            .child(
                div().child(title).child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Read-only worksheet"),
                ),
            )
            .child(if busy {
                Button::new("cancel")
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(token) = &this.running {
                            token.cancel();
                            this.status = "Cancelling…".into();
                            cx.notify();
                        }
                    }))
            } else {
                Button::new("run")
                    .primary()
                    .label("Run  ⌘↵")
                    .disabled(self.db.is_none())
                    .on_click(cx.listener(|this, _, w, cx| this.run_editor(w, cx)))
            })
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
            .w(px(200.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(div().p_2().child(if let Some(ns) = &self.namespace {
                Button::new("back")
                    .ghost()
                    .label(format!("‹  {ns}"))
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
                    .label("Catalog  ↻")
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.db.is_some() {
                            this.load_catalog(None, w, cx);
                        } else {
                            this.connect(w, cx);
                        }
                    }))
            }))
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
                                        .label(if tables {
                                            name.clone()
                                        } else {
                                            format!("›  {name}")
                                        })
                                        .disabled(
                                            this.loading || (tables && this.running.is_some()),
                                        )
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            if let (Some(ns), Some(db)) =
                                                (&this.namespace, &this.db)
                                            {
                                                let qualified = db.quote(&[ns, &name]);
                                                this.query(
                                                    format!("SELECT * FROM {qualified} LIMIT 200"),
                                                    format!("Preview · {ns}.{name}"),
                                                    w,
                                                    cx,
                                                );
                                            } else {
                                                this.load_catalog(Some(name.clone()), w, cx);
                                            }
                                        }))
                                })
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1(),
            )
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
        let result_bar = div()
            .flex()
            .items_center()
            .gap_2()
            .border_y_1()
            .border_color(cx.theme().border)
            .px_3()
            .py_1()
            .child(div().flex_1().text_sm().child(self.origin.clone()))
            .child(
                Button::new("copy")
                    .ghost()
                    .compact()
                    .label("Copy cells")
                    .disabled(self.table.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.copy(false, cx))),
            )
            .child(
                Button::new("copy-row")
                    .ghost()
                    .compact()
                    .label("Copy row")
                    .disabled(self.table.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.copy(true, cx))),
            );
        let results = div()
            .key_context("AditGrid")
            .on_action(cx.listener(|this, _: &CopyCells, _, cx| this.copy(false, cx)))
            .min_h_0()
            .flex_1()
            .when_some(self.table.as_ref(), |d, t| {
                d.child(DataTable::new(t).stripe(true))
            });
        div()
            .size_full()
            .flex()
            .key_context("AditWorksheet")
            .on_action(cx.listener(|this, _: &RunSql, w, cx| this.run_editor(w, cx)))
            .child(self.catalog(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(self.toolbar(cx))
                    .child(
                        Editor::new(&self.editor)
                            .aria_label("SQL worksheet")
                            .h(px(185.))
                            .bordered(false),
                    )
                    .child(result_bar)
                    .child(results)
                    .child(
                        div()
                            .id("query-status")
                            .role(gpui_kit::Role::Status)
                            .aria_label(self.status.clone())
                            .px_3()
                            .py_2()
                            .text_xs()
                            .child(self.status.clone()),
                    ),
            )
    }
}
