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
    ActiveTheme as _, Disableable as _, Icon, IconName, StyledExt as _,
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
    connect_error: Option<String>,
    show_details: bool,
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
                        this.load_catalog(None, w, cx);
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
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::connection_message;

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
