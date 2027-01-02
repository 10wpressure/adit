use super::{
    drafts::{self, Store},
    worksheet::{CatalogView, Worksheet, WorksheetEvent},
};
use adit::{
    config::Config,
    conn::{self, ProfileRow, Registry},
    db::{SHUTDOWN_GRACE, error::whole},
};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, StyledExt as _, Theme, ThemeMode, WindowExt as _,
    button::{Button, ButtonVariants},
    dialog::DialogFooter,
    input::ShowCompletions,
};
use gpui_kit::{
    self as gpui, AppContext as _, Context, Entity, IntoElement, KeyBinding, Menu, MenuItem,
    Render, Window, WindowOptions, div, prelude::*, px,
};
use std::{collections::HashMap, sync::Arc};
use tokio::{runtime::Handle, sync::Mutex};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

gpui::actions!(adit_gui, [RunSql, FindTable, NewWorksheet, CopyCells, Quit]);

#[derive(Clone)]
pub(super) struct Worker {
    pub runtime: Handle,
    pub tasks: TaskTracker,
    pub stop: CancellationToken,
    pub registry: Arc<Mutex<Registry>>,
}

pub(super) fn run() -> anyhow::Result<()> {
    adit::config::use_desktop_helper_path();
    let runtime = tokio::runtime::Runtime::new()?;
    let path = Config::path();
    let (config, message) = match Config::load(&path) {
        Ok(config) => {
            let warnings = config.warnings().join("\n");
            (config, warnings)
        }
        Err(e) => (Config::default(), whole(&e)),
    };
    let reg = Registry::new(config).read_only();
    let mut profiles = reg.rows();
    profiles.sort_by_cached_key(|row| {
        row.group.as_ref().map_or((true, 0, String::new()), |g| {
            (false, g.rank, g.name.clone())
        })
    });
    let worker = Worker {
        runtime: runtime.handle().clone(),
        tasks: TaskTracker::new(),
        stop: CancellationToken::new(),
        registry: Arc::new(Mutex::new(reg)),
    };
    let app_worker = worker.clone();
    let startup_error = std::rc::Rc::new(std::cell::RefCell::new(None));
    let err = startup_error.clone();
    gpui::application()
        .with_assets(gpui::assets::Assets)
        .run(move |cx| {
            gpui::init(cx);
            let saved =
                std::fs::read_to_string(path.with_file_name("gui-theme")).unwrap_or_default();
            let mode = if saved.trim() == "light" {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            };
            apply_theme(mode, cx);
            cx.set_app_identity("io.adit.desktop", "Adit");
            cx.bind_keys([
                KeyBinding::new("ctrl-n", ShowCompletions, Some("AditWorksheet > Input")),
                KeyBinding::new("cmd-p", FindTable, Some("AditWorksheet")),
                KeyBinding::new("cmd-t", NewWorksheet, Some("AditWorksheet")),
                KeyBinding::new("cmd-enter", RunSql, Some("AditWorksheet > Input")),
                KeyBinding::new("cmd-c", CopyCells, Some("AditGrid")),
                KeyBinding::new("cmd-q", Quit, None),
            ]);
            cx.set_menus([Menu::new("Adit").items([MenuItem::action("Quit Adit", Quit)])]);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let window = gpui::open_window(WindowOptions::default(), cx, move |window, cx| {
                window.set_window_title("Adit");
                let draft_dir = drafts::directory(&path);
                let (store, draft_error) = match draft_dir
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .and_then(|dir| Store::load(dir.clone()))
                {
                    Ok(store) => (store, String::new()),
                    Err(e) => (None, format!("Drafts are in memory only. {e}")),
                };
                let desktop = cx.new(|_| Desktop {
                    draft_dir: draft_dir.ok(),
                    store,
                    draft_error,
                    autosave: None,
                    profiles,
                    sheets: HashMap::new(),
                    active: None,
                    catalog: None,
                    worker: app_worker,
                    message,
                });
                Desktop::handle_quit(&desktop, window, cx);
                desktop
            });
            cx.spawn(async move |cx| {
                if let Err(e) = window.await {
                    *err.borrow_mut() = Some(e);
                    cx.update(|cx| cx.quit());
                } else {
                    cx.update(|cx| cx.activate(true));
                }
            })
            .detach();
        });
    worker.stop.cancel();
    adit::config::end_secret_helpers();
    worker.tasks.close();
    runtime.block_on(async {
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, worker.tasks.wait()).await;
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, conn::close_all(&worker.registry)).await;
    });
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    startup_error.take().map_or(Ok(()), Err)
}

fn apply_theme(mode: ThemeMode, cx: &mut gpui::App) {
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        let color =
            |dark, light| gpui::Hsla::from(gpui::rgb(if mode.is_dark() { dark } else { light }));
        theme.background = color(0x17_1c_23, 0xff_ff_ff);
        theme.sidebar = color(0x10_16_1c, 0xf3_f6_f8);
        theme.border = color(0x31_3b_46, 0xd5_df_e3);
        theme.muted_foreground = color(0xa2_af_bb, 0x54_65_74);
        theme.primary = color(0x82_de_ca, 0x00_6c_5b);
        theme.primary_foreground = color(0x0c_2e_27, 0xff_ff_ff);
        theme.primary_hover = color(0xa1_ea_d9, 0x00_5a_4b);
        theme.primary_active = color(0x63_c5_af, 0x00_4c_40);
        theme.button_primary = theme.primary;
        theme.button_primary_foreground = theme.primary_foreground;
        theme.button_primary_hover = theme.primary_hover;
        theme.button_primary_active = theme.primary_active;
        theme.ring = theme.primary;
        theme.drag_border = theme.primary;
        theme.warning = color(0xf6_c5_73, 0x87_4d_00);
        theme.list_active = color(0x23_44_3e, 0xd8_ee_e8);
        theme.table = theme.background;
        theme.table_head = theme.sidebar;
        theme.table_head_foreground = theme.muted_foreground;
        theme.table_row_border = theme.border;
    });
}

// The profile key already owns the default database, even when the URL chose it.
fn database_key(profile: &str, default: Option<&str>, selected: Option<&str>) -> String {
    conn::conn_key(profile, selected.filter(|name| Some(*name) != default))
}

struct Desktop {
    profiles: Vec<ProfileRow>,
    active: Option<String>,
    catalog: Option<Entity<CatalogView>>,
    sheets: HashMap<String, Entity<Worksheet>>,
    worker: Worker,
    message: String,
    draft_dir: Option<std::path::PathBuf>,
    store: Option<Store>,
    draft_error: String,
    autosave: Option<gpui::Task<()>>,
}

pub(super) fn confirm(
    window: &mut Window,
    cx: &mut gpui::App,
    title: String,
    detail: &'static str,
    label: &'static str,
    destructive: bool,
    action: impl Fn(&mut Window, &mut gpui::App) + Clone + 'static,
) {
    window.open_dialog(cx, move |dialog, _, _| {
        let action = action.clone();
        // Only explicit activation of the destructive button may discard SQL.
        dialog
            .centered()
            .close_button(false)
            .title(title.clone())
            .child(detail)
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel")
                            .primary()
                            .label("Cancel")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("confirm")
                            .when(destructive, ButtonVariants::danger)
                            .label(label)
                            .on_click(move |_, w, cx| {
                                w.close_dialog(cx);
                                action(w, cx);
                            }),
                    ),
            )
    });
}

impl Desktop {
    fn handle_quit(desktop: &Entity<Self>, window: &Window, cx: &mut gpui::App) {
        let view = desktop.downgrade();
        let should_close = move |w: &mut Window, cx: &mut gpui::App| {
            view.update(cx, |this, cx| this.should_close(w, cx))
                .unwrap_or(false)
        };
        window.on_window_should_close(cx, should_close.clone());
        let handle = window.window_handle();
        cx.on_action(move |_: &Quit, cx| {
            // The key binding can dispatch while the window is still borrowed.
            let should_close = should_close.clone();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, w, cx| {
                    if should_close(w, cx) {
                        w.remove_window();
                    }
                });
            });
        });
    }

    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if window.has_active_dialog(cx) {
            return false;
        }
        if self.store.is_some() {
            if self.save(cx) {
                return true;
            }
            confirm(
                window,
                cx,
                "Couldn’t save worksheet drafts".into(),
                "Cancel to keep working and retry. Quitting now loses changes since the last successful save.",
                "Quit without saving",
                true,
                |w, _| w.remove_window(),
            );
            return false;
        }
        if !self
            .sheets
            .values()
            .any(|sheet| sheet.read(cx).has_drafts(cx))
        {
            return true;
        }
        confirm(
            window,
            cx,
            "Discard worksheet drafts and quit Adit?".into(),
            "Quitting discards all worksheet drafts and results across all profiles.",
            "Discard and Quit",
            true,
            |w, _| w.remove_window(),
        );
        false
    }

    fn snapshot(
        sheets: &HashMap<String, Entity<Worksheet>>,
        store: &mut Store,
        cx: &gpui::App,
    ) -> anyhow::Result<()> {
        for sheet in sheets.values() {
            let sheet = sheet.read(cx);
            if let Some(key) = sheet.draft_key() {
                store.sheets.insert(key, sheet.drafts(cx));
            }
        }
        store.save()
    }

    fn save(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(store) = &mut self.store else {
            return true;
        };
        let result = Self::snapshot(&self.sheets, store, cx);
        self.draft_error = result.err().map_or_else(String::new, |e| {
            format!("Couldn’t save drafts. Changes are in memory only. {e}")
        });
        cx.notify();
        self.draft_error.is_empty()
    }

    fn set_retention(&mut self, enabled: bool, cx: &mut Context<Self>) -> anyhow::Result<()> {
        if enabled {
            let mut store = Store::create(
                self.draft_dir
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("No local draft directory"))?,
            )?;
            Self::snapshot(&self.sheets, &mut store, cx)?;
            self.store = Some(store);
        } else if let Some(store) = &self.store {
            store.erase()?;
            self.autosave = None;
            self.store = None;
        }
        Ok(())
    }

    fn draft_switch(&self, cx: &Context<Self>) -> Button {
        let enable = self.store.is_none();
        let (label, title, detail, action) = if enable {
            (
                "Remember drafts…",
                "Remember worksheet drafts?",
                "Adit will save SQL for profiles in this configuration as plain text on this Mac, including any secrets you type. Reopening a profile restores tabs without running SQL.",
                "Enable saving",
            )
        } else {
            (
                "Turn off and erase drafts…",
                "Turn off saving and erase drafts?",
                "Delete saved SQL for this configuration on this Mac. Open tabs will stay in memory until you close them.",
                "Erase saved drafts",
            )
        };
        Button::new("draft-mode")
            .ghost()
            .label(label)
            .on_click(cx.listener(move |_, _, w, cx| {
                let view = cx.weak_entity();
                confirm(
                    w,
                    cx,
                    title.into(),
                    detail,
                    action,
                    !enable,
                    move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.draft_error = this
                                .set_retention(enable, cx)
                                .err()
                                .map_or_else(String::new, |e| {
                                    format!("Couldn’t change draft settings. {e}")
                                });
                            cx.notify();
                        });
                    },
                );
            }))
    }

    fn theme_switch(cx: &mut Context<Self>) -> Button {
        let (next, icon, label) = if cx.theme().is_dark() {
            (ThemeMode::Light, IconName::Sun, "Use light theme")
        } else {
            (ThemeMode::Dark, IconName::Moon, "Use dark theme")
        };
        Button::new("theme")
            .ghost()
            .icon(icon)
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                apply_theme(next, cx);
                if let Err(e) = adit::config_edit::write_atomically(
                    &Config::path().with_file_name("gui-theme"),
                    next.name(),
                ) {
                    this.message = format!("Couldn't save the theme preference. {}", whole(&e));
                }
                cx.notify();
            }))
    }

    fn select(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.active.as_deref() == Some(key) {
            return;
        }
        if let Some(sheet) = self.active.as_ref().and_then(|key| self.sheets.get(key)) {
            sheet.update(cx, Worksheet::leave);
        }
        self.active = Some(key.to_owned());
        // Each connection owns its editors, catalog and async replies for its lifetime.
        let sheet = self.sheets.entry(key.to_owned()).or_insert_with(|| {
            let sheet = cx.new(|cx| Worksheet::new(key, self.worker.clone(), window, cx));
            cx.subscribe_in(&sheet, window, Self::on_worksheet).detach();
            sheet
        });
        self.catalog = Some(cx.new(|cx| CatalogView::new(sheet.clone(), cx)));
        cx.notify();
    }

    fn on_worksheet(
        &mut self,
        source: &Entity<Worksheet>,
        event: &WorksheetEvent,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorksheetEvent::SelectDatabase(database) => {
                let Some(active) = self.active.as_deref() else {
                    return;
                };
                if self.sheets.get(active) != Some(source) {
                    return;
                }
                let (profile, _) = conn::split_conn(active);
                let default = self.sheets.get(profile).and_then(|s| s.read(cx).database());
                let target = database_key(profile, default, database.as_deref());
                self.select(&target, w, cx);
            }
            WorksheetEvent::Connected => {
                if let Some(store) = &mut self.store
                    && let Some(key) = source.read(cx).draft_key()
                    && let Some(tabs) = store.sheets.remove(&key)
                {
                    source.update(cx, |sheet, cx| sheet.restore(tabs, w, cx));
                }
            }
            WorksheetEvent::Edited if self.store.is_some() => {
                let timer = cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs(1));
                self.autosave = Some(cx.spawn(async move |this, cx| {
                    timer.await;
                    let _ = this.update(cx, Self::save);
                }));
            }
            WorksheetEvent::Edited => {}
            WorksheetEvent::ClosedDraft => {
                self.autosave = None;
                self.save(cx);
            }
        }
    }

    fn profile_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut profiles = div()
            .id("profiles")
            .when(self.active.is_some(), |p| p.max_h(gpui::relative(0.5)))
            .pb_2()
            .min_h_0()
            .overflow_y_scroll()
            .px_2();
        let mut previous = None;
        for (index, profile) in self.profiles.iter().enumerate() {
            let group = profile.group.as_ref().map(|g| g.name.as_str());
            if previous != Some(group) {
                profiles = profiles.child(
                    div()
                        .id(("group", index))
                        .role(gpui::Role::Label)
                        .aria_label(group.unwrap_or("Ungrouped").to_owned())
                        .px_2()
                        .pt_3()
                        .pb_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().muted_foreground)
                        .child(group.unwrap_or("Ungrouped").to_owned()),
                );
                previous = Some(group);
            }
            let name = profile.name.clone();
            let active = self
                .active
                .as_deref()
                .is_some_and(|key| conn::split_conn(key).0 == name);
            profiles = profiles.child(
                Button::new(("profile", index))
                    .ghost()
                    .w_full()
                    .accessibility_label(if profile.production {
                        format!("{name}, production")
                    } else {
                        name.clone()
                    })
                    .tooltip(name.clone())
                    .when(active, |b| b.bg(cx.theme().list_active))
                    .child(Icon::new(IconName::HardDrive).text_color(if active {
                        cx.theme().primary
                    } else {
                        cx.theme().muted_foreground
                    }))
                    .child(div().flex_1().truncate().child(name.clone()))
                    .when(profile.production, |b| {
                        b.child(div().text_xs().text_color(cx.theme().warning).child("Prod"))
                    })
                    .on_click(cx.listener(move |this, _, w, cx| this.select(&name, w, cx))),
            );
        }
        profiles
    }
}

impl Render for Desktop {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let side = div()
            .flex()
            .flex_col()
            .w(px(228.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .text_sm()
                    .font_semibold()
                    .child("Connections"),
            )
            .child(self.profile_list(cx))
            .when_some(self.catalog.clone(), gpui::ParentElement::child)
            .child(
                div()
                    .mt_auto()
                    .flex_shrink_0()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .flex()
                    .flex_col()
                    .items_start()
                    .child(self.draft_switch(cx))
                    .child(Self::theme_switch(cx)),
            );
        let sheet = self.active.as_ref().and_then(|name| self.sheets.get(name));
        let main = div().flex_1().min_w_0().size_full();
        let main = if let Some(view) = sheet {
            main.child(view.clone())
        } else {
            main.flex()
                .flex_col()
                .gap_3()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .size(px(32.))
                        .text_color(cx.theme().primary),
                )
                .child(if self.profiles.is_empty() {
                    format!("Add a profile in {}", Config::path().display())
                } else {
                    "Select a connection to open a worksheet".into()
                })
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .when(!self.draft_error.is_empty(), |d| {
                d.child(
                    div()
                        .id("draft-error")
                        .role(gpui::Role::Alert)
                        .aria_label(self.draft_error.clone())
                        .px_3()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child(self.draft_error.clone()),
                )
            })
            .when(!self.message.is_empty(), |d| {
                d.child(div().px_3().py_2().text_sm().child(self.message.clone()))
            })
            .child(div().flex().flex_1().min_h_0().child(side).child(main))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_selection_reuses_the_default_and_scopes_other_sheets() {
        let default = Some("main");
        assert_eq!(database_key("work", default, None), "work");
        assert_eq!(database_key("work", default, default), "work");
        assert_eq!(database_key("work", default, Some("other")), "work/other");
        assert_eq!(database_key("test", default, Some("other")), "test/other");
        let key = database_key("work", default, Some("other/2026"));
        assert_eq!(conn::split_conn(&key), ("work", Some("other/2026")));
    }
}
