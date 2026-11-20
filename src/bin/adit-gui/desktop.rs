use super::worksheet::Worksheet;
use adit::{
    config::Config,
    conn::{self, ProfileRow, Registry},
    db::SHUTDOWN_GRACE,
};
use gpui_kit::component::{
    ActiveTheme as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{
    self as gpui, AppContext as _, Context, Entity, IntoElement, KeyBinding, Menu, MenuItem,
    Render, Window, WindowOptions, div, prelude::*, px,
};
use std::{collections::HashMap, sync::Arc};
use tokio::{runtime::Handle, sync::Mutex};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

gpui::actions!(adit_gui, [RunSql, CopyCells, Quit]);

#[derive(Clone)]
pub(super) struct Worker {
    pub runtime: Handle,
    pub tasks: TaskTracker,
    pub stop: CancellationToken,
    pub registry: Arc<Mutex<Registry>>,
}

pub(super) fn run() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let path = Config::path();
    let (config, message) = match Config::load(&path) {
        Ok(config) => {
            let warnings = config.warnings().join("\n");
            (config, warnings)
        }
        Err(e) => (Config::default(), adit::ui::whole(&e)),
    };
    let reg = Registry::new(config).read_only();
    let profiles = reg.rows();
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
            cx.set_app_identity("io.adit.desktop", "Adit");
            cx.bind_keys([
                KeyBinding::new("cmd-enter", RunSql, Some("AditWorksheet > Input")),
                KeyBinding::new("cmd-c", CopyCells, Some("AditGrid")),
                KeyBinding::new("cmd-q", Quit, None),
            ]);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.set_menus([Menu::new("Adit").items([MenuItem::action("Quit Adit", Quit)])]);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let window = gpui::open_window(WindowOptions::default(), cx, |window, cx| {
                window.set_window_title("Adit");
                cx.new(|_| Desktop {
                    profiles,
                    sheets: HashMap::new(),
                    active: None,
                    worker: app_worker,
                    message,
                })
            });
            if let Err(e) = window {
                *err.borrow_mut() = Some(e);
                cx.quit();
            } else {
                cx.activate(true);
            }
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

struct Desktop {
    profiles: Vec<ProfileRow>,
    active: Option<String>,
    sheets: HashMap<String, Entity<Worksheet>>,
    worker: Worker,
    message: String,
}

impl Desktop {
    fn select(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.active = Some(name.to_owned());
        self.sheets
            .entry(name.to_owned())
            .or_insert_with(|| cx.new(|cx| Worksheet::new(name, self.worker.clone(), window, cx)));
        cx.notify();
    }
}

impl Render for Desktop {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut profiles = div()
            .id("profiles")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2();
        for (index, profile) in self.profiles.iter().enumerate() {
            let name = profile.name.clone();
            let group = profile.group.as_ref().map(|g| g.name.as_str());
            let context = [group, profile.production.then_some("production")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let active = self.active.as_ref() == Some(&name);
            profiles = profiles.child(
                div()
                    .mb_1()
                    .rounded_md()
                    .when(active, |d| d.bg(cx.theme().accent))
                    .child(
                        Button::new(("profile", index))
                            .ghost()
                            .w_full()
                            .label(profile.name.clone())
                            .on_click(cx.listener(move |this, _, w, cx| this.select(&name, w, cx))),
                    )
                    .when(!context.is_empty(), |d| {
                        d.child(
                            div()
                                .px_2()
                                .pb_1()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(context),
                        )
                    }),
            );
        }
        let side = div()
            .flex()
            .flex_col()
            .w(px(190.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(div().px_3().py_3().text_sm().child("Connections"))
            .child(profiles);
        let sheet = self.active.as_ref().and_then(|name| self.sheets.get(name));
        let main = div().flex_1().min_w_0().size_full();
        let main = if let Some(view) = sheet {
            main.child(view.clone())
        } else {
            main.flex()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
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
            .when(!self.message.is_empty(), |d| {
                d.child(div().px_3().py_2().text_sm().child(self.message.clone()))
            })
            .child(div().flex().flex_1().min_h_0().child(side).child(main))
    }
}
