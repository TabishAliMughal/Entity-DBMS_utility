//! The transaction the user has open on a connection. There is at most one per connection; the
//! editor tabs and the data grid of that connection all work in it until it ends.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use dbms_core::{Batch, DataSet, DbError, Dialect, QueryOpts, Result, Session, edit};
use dbms_drivers::Connection;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex};
use gpui_kit::*;

/// One database session and whether a transaction is open on it.
#[derive(Default)]
pub struct Tx {
    pub session: tokio::sync::Mutex<Option<Box<dyn Session>>>,
    open: AtomicBool,
}

impl Tx {
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub fn set_open(&self, open: bool) {
        self.open.store(open, Ordering::Release);
    }
}

/// Where a connection keeps the session of its open transaction.
pub type Slot = Arc<Mutex<Option<Arc<Tx>>>>;

/// The open transaction of a connection, if there is one.
pub fn current(slot: &Slot) -> Option<Arc<Tx>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).clone().filter(|tx| tx.is_open())
}

pub fn keep(slot: &Slot, tx: Arc<Tx>) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
}

/// Opens a transaction on a session of its own.
pub async fn begin(connection: Arc<Connection>, dialect: Dialect, slot: Slot) -> Result<()> {
    let mut session = connection.driver.session().await?;
    if let Some(statement) = edit::begin(dialect) {
        session.execute(statement).await?;
    }
    let tx = Arc::new(Tx::default());
    *tx.session.lock().await = Some(session);
    tx.set_open(true);
    keep(&slot, tx);
    Ok(())
}

/// Commits or rolls back the open transaction. It stays open when the server refuses to commit.
pub async fn end(slot: Slot, commit: bool) -> Result<()> {
    let Some(tx) = current(&slot) else { return Ok(()) };
    let mut held = tx.session.lock().await;
    let Some(session) = held.as_mut() else { return Ok(()) };
    let done = session.execute(if commit { "COMMIT" } else { "ROLLBACK" }).await;
    // A lost connection has taken the transaction with it.
    if done.is_ok() || !commit || matches!(done, Err(DbError::Connect(_) | DbError::Tls(_))) {
        tx.set_open(false);
    }
    done.map(drop)
}

/// A statement's whole result, read in `tx` so that it shows what is not committed yet.
pub async fn fetch(tx: &Tx, sql: &str) -> Result<DataSet> {
    let mut held = tx.session.lock().await;
    let Some(session) = held.as_mut() else { return Err(DbError::Other("the transaction's session is gone".into())) };
    let (out, mut incoming) = tokio::sync::mpsc::channel(4);
    let collect = async {
        let mut data = DataSet::default();
        while let Some(batch) = incoming.recv().await {
            match batch {
                Batch::Columns(columns) => data.columns = columns,
                Batch::Rows(mut rows) => data.rows.append(&mut rows),
                Batch::Affected(_) => {}
            }
        }
        data
    };
    let (done, data) = tokio::join!(session.query(sql, QueryOpts::default(), out), collect);
    done.map(|()| data)
}

/// The strip that says a transaction is open, with the two ways out of it.
pub fn banner(
    commit: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    rollback: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    h_flex()
        .flex_none()
        .gap_2()
        .px_3()
        .py_1()
        .items_center()
        .bg(cx.theme().warning.opacity(0.22))
        .border_b_1()
        .border_color(cx.theme().warning)
        .text_sm()
        .child(div().font_weight(FontWeight::SEMIBOLD).child("Transaction open"))
        .child(div().flex_1().text_xs().child("Nothing is saved for others until you commit."))
        .child(Button::new("banner-commit").label("Commit").primary().xsmall().on_click(commit))
        .child(Button::new("banner-rollback").label("Rollback").outline().xsmall().on_click(rollback))
}
