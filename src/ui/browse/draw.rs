use super::{Browse, Column, FIELDS, Field};
use crate::db::{NextPage, PgPage, QueryResult};
use crate::ui::draw::display;

fn column(c: Option<&Column>) -> String {
    c.map_or_else(
        || "—".into(),
        |(name, kind)| format!("{} {}", display(name), display(kind)),
    )
}

fn direction(descending: bool) -> String {
    if descending { "DESC" } else { "ASC" }.into()
}

impl Browse {
    pub(in crate::ui) fn summary(&self, result: &QueryResult, row: usize, col: usize) -> String {
        let table = &self.table;
        let next = match self.next {
            NextPage::Unknown => "unknown",
            NextPage::More => "yes",
            NextPage::End => "no",
        };
        let heading = format!(
            "{} / {} · read-only · page {} · next {next}",
            display(&table.connection),
            display(&table.database),
            self.applied.offset / PgPage::SIZE + 1
        );
        if let Some(d) = &self.draft {
            let [first, second] = &d.fields.order;
            let [filter, value, order, direction, then, then_direction] = FIELDS.map(|field| {
                let text = match field {
                    Field::Filter => column(d.fields.filter.as_ref()),
                    Field::Value => format!("{:?}", d.fields.value),
                    Field::Order => column(first.0.as_ref()),
                    Field::Direction => direction(first.1),
                    Field::Then => column(second.0.as_ref()),
                    Field::ThenDirection => direction(second.1),
                };
                if field == d.at {
                    format!("▶ {text} ◀")
                } else {
                    text
                }
            });
            return format!(
                "{heading}\nFilter  {filter} = {value}\nOrder   {order} {direction}\nThen    {then} {then_direction}\nTab move · ←/→ choose · Ctrl+U clear value · Enter apply · Esc back"
            );
        }
        let binds = display(self.applied.request.bindings());
        let hint = if self.applied.fields.order[0].0.is_none() {
            "Unordered · f to choose server order before paging"
        } else {
            "Ties or live changes can shift rows · deep OFFSET costs more"
        };
        let detail =
            result
                .rows
                .get(row)
                .and_then(|r| r.get(col))
                .map_or_else(String::new, |value| {
                    let cell = (row, col);
                    if result.is_null(row, col) {
                        "SQL NULL".into()
                    } else if result.unreadable.contains(&cell) {
                        "unreadable".into()
                    } else if result.not_text.contains(&cell) {
                        "invalid UTF-8".into()
                    } else if result.truncated_cells.contains(&cell) {
                        "truncated".into()
                    } else {
                        format!("{value:?}")
                    }
                });
        format!(
            "{heading}\n{}\n{binds}\n{hint}\n{detail}",
            display(self.applied.request.sql())
        )
    }
}
