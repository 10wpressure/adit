use super::Worksheet;
use adit::{
    db::{Db, error::whole},
    ui::complete::{Tables, ranked_indices},
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, Task, Window,
    component::{
        IndexPath,
        list::{List, ListDelegate, ListEvent, ListItem, ListState},
    },
    div,
    prelude::*,
    px,
};

#[derive(Default)]
struct Matches {
    items: Vec<(String, String, String)>,
    found: Vec<usize>,
    query: String,
}

impl Matches {
    fn populate(&mut self, tables: Tables) {
        for (schema, names) in tables {
            for name in names {
                self.items
                    .push((format!("{schema}.{name}"), schema.clone(), name));
            }
        }
        self.items.sort_unstable();
        self.filter();
    }

    fn filter(&mut self) {
        self.found = if self.query.is_empty() {
            (0..self.items.len()).collect()
        } else {
            ranked_indices(&self.query, self.items.iter().map(|t| t.0.as_str()))
        };
    }

    fn item(&self, index: usize) -> Option<&(String, String, String)> {
        self.items.get(*self.found.get(index)?)
    }
}

impl ListDelegate for Matches {
    type Item = ListItem;
    fn items_count(&self, _: usize, _: &App) -> usize {
        self.found.len()
    }
    fn set_selected_index(
        &mut self,
        _: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
    }
    fn perform_search(
        &mut self,
        q: &str,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        q.clone_into(&mut self.query);
        self.filter();
        Task::ready(())
    }
    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let (label, schema, name) = self.item(ix.row)?;
        Some(
            ListItem::new(ix.row)
                .accessibility_label(label.clone())
                .child(format!("{schema}  /  {name}")),
        )
    }
}

pub(super) struct Picker {
    list: Entity<ListState<Matches>>,
    status: String,
}

impl Picker {
    pub(super) fn view(&self, _: &App) -> impl IntoElement + use<> {
        div()
            .h(px(230.))
            .flex()
            .flex_col()
            .when(!self.status.is_empty(), |d| d.child(self.status.clone()))
            .child(List::new(&self.list).search_placeholder("Search tables…"))
    }
}

impl Worksheet {
    pub(crate) fn leave(&mut self, cx: &mut Context<Self>) {
        self.search = None;
        self.dismiss_completions(cx);
    }

    pub(super) fn find_table(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(db)) = (self.completion.clone(), self.db.clone()) else {
            return;
        };
        if let Some(picker) = &self.search {
            picker.list.update(cx, |list, cx| list.focus(w, cx));
            return;
        }
        self.dismiss_completions(cx);
        let list = cx.new(|cx| ListState::new(Matches::default(), w, cx).searchable(true));
        cx.subscribe_in(&list, w, Self::on_search).detach();
        list.update(cx, |state, cx| state.focus(w, cx));
        let id = list.entity_id();
        self.search = Some(Picker {
            list,
            status: "Loading tables…".into(),
        });
        let namespace = self.namespace.clone();
        self.job(
            async move {
                if matches!(&*db, Db::ClickHouse(_) | Db::MySql(_)) {
                    let ns = namespace
                        .ok_or_else(|| anyhow::anyhow!("Select a database in the catalog first"))?;
                    let (names, partial) =
                        super::visible_tables(db.tables_with_truncation(&ns).await?);
                    Ok((Tables::from([(ns, names)]), partial))
                } else {
                    session.tables().await
                }
            },
            w,
            cx,
            move |this, result, w, cx| {
                let Some(picker) = this.search.as_mut().filter(|p| p.list.entity_id() == id) else {
                    return;
                };
                match result {
                    Err(e) => picker.status = whole(&e),
                    Ok((tables, partial)) => {
                        picker.status = picker.list.update(cx, |list, cx| {
                            list.delegate_mut().populate(tables);
                            let count = list.delegate().items.len();
                            let first =
                                (!list.delegate().found.is_empty()).then(IndexPath::default);
                            list.set_selected_index(first, w, cx);
                            cx.notify();
                            super::catalog_status(count, partial).into()
                        });
                    }
                }
            },
        );
        cx.notify();
    }

    fn on_search(
        &mut self,
        list: &Entity<ListState<Matches>>,
        event: &ListEvent,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search.as_ref().is_none_or(|p| &p.list != list) {
            return;
        }
        match *event {
            ListEvent::Cancel => self.select(self.active, w, cx),
            ListEvent::Confirm(ix) => {
                if let Some((_, ns, name)) = list.read(cx).delegate().item(ix.row).cloned() {
                    self.preview(ns, name, w, cx);
                }
            }
            ListEvent::Select(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn narrowing_a_large_catalog() {
        let mut items = Matches::default();
        items.populate(Tables::from([(
            "audit".into(),
            (0..10_000).map(|i| format!("order_{i:04}")).collect(),
        )]));
        let start = std::time::Instant::now();
        for ch in "ord9999".chars() {
            items.query.push(ch);
            items.filter();
        }
        eprintln!("10k catalog, 7 keystrokes: {:?}", start.elapsed());
        assert_eq!(items.item(0).map(|v| v.2.as_str()), Some("order_9999"));
    }

    #[test]
    fn search_keeps_qualified_names_intact() {
        let mut items = Matches {
            query: "audit.ord".into(),
            ..Default::default()
        };
        items.populate(Tables::from([
            ("audit".into(), vec!["orders.v2".into()]),
            ("other".into(), vec!["orders.v2".into()]),
        ]));
        assert_eq!(items.found.len(), 1);
        assert_eq!(
            items.item(0).map(|(_, s, t)| (s.as_str(), t.as_str())),
            Some(("audit", "orders.v2"))
        );
    }
}
