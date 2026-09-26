# Scope

## MVP — ClickHouse end to end

Connect from config, browse the catalog, edit/run one complete SQL statement,
inspect a bounded result preview, cancel and recover from errors. Prove the
keyboard workflow before adding engines.

Required:

- Modal editor, three panes and contextual keyboard hints.
- Responsive connect, catalog, secret resolution and query IO.
- Bounded preview: initially 10,000 rows, 16 MiB retained cell data and 1 MiB
  per decoded row; virtualized drawing and visible truncation.
- Verified server-enforced read-only policy, including reconnect and concurrent
  request tests in a disposable fixture. Single-connection pooling is not proof.
- Server cancellation with honest pending/confirmed/unknown states.
- Visible profile/database identity, production marker and TLS verification state.
- Copyable errors/cells, explicit partial-result state and safe terminal rendering.
- Secrets resolved lazily, never persisted in config/logs.

## Delivery order and acceptance

1. validate transport, dynamic metadata, exact display and cancel
   feasibility. Config work can proceed independently.
2. concrete ClickHouse driver/catalog; no second real engine gate.
3. bounded async execution and real cancellation;
   server read-only enforcement.
4. integrate the complete workflow. Its fixture-only editor
   experiment may run early, before backend dependencies clear.

MVP acceptance includes empty/duplicate columns, large exact numeric values,
late stream errors, a slow consumer, cancellation races, denied cancellation,
reconnect, unsafe config and terminal restoration. Verify server disappearance
for successful cancellation; a responsive UI alone is insufficient.

Target first interactive frame under 100 ms for a release build on the
Mac, measured over repeated runs with fixture config. Measure connection and
credential resolution separately; network latency is not part of that target.

## Deferred

Completion is the first usability candidate after the workflow is demonstrated.
Also deferred: MySQL/PostgreSQL, history, saved queries, export, theme imports,
connection wizard, result tabs, concurrent user queries, disk spooling and full
result paging. Keep the catalog useful for later completion without building a
completion framework now.

## Non-goals

Grid editing, schema diff, query plan visualization, migrations and transaction
management. DataGrip remains the tool for heavier work.

## Why build it

The goal is a comfortable modal terminal workflow for personal use. Existing
clients may already cover the database functionality. Judge this project by its
own usability experiment; scope creep is a risk, not a proven explanation for
other projects' maintenance history.
