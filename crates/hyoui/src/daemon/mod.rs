//! hyoui daemon (DR-0008 §Consequences、DR-0007 MVP scope)。
//!
//! 1 session = 子 PTY 1 つ + Unix socket bind + scrollback ring buffer +
//! attach 中の N clients。protocol module (`crate::protocol`) を使って各 client と
//! frame レベルで通信する。
//!
//! ## 担う機能
//!
//! - 子 PTY spawn + listener bind + handshake
//! - raw data 中継 + detach + clean shutdown
//! - multi-attach + bounded mpsc (backpressure DR-0008 §8.2)
//! - lock + leader + mode change (wait queue 未実装、wait=true でも Denied)
//! - status / tail (subscription 切替)
//!   - wait は daemon protocol に持たず、CLI 側の state polling で行う (DR-0006 §9)
//!
//! ## 関連
//!
//! - DR-0005 (思想), DR-0006 (CLI ground rules), DR-0007 (MVP scope), DR-0008 (protocol)
//! - docs/findings/2026-05-26-multi-attach.md (poll パターン)
//! - docs/findings/2026-05-26-daemon-fork.md (`--detached` 起動の pipe 同期)

mod accept;
mod broadcast;
mod config;
mod control;
mod lock;
mod pty;
mod record;
mod reducer;
mod screen;
mod session;
mod tail;
pub mod upgrade;

pub use config::{
    ChildLaunch, ChildSuspendPolicy, DaemonConfig, SIZE_MAX, SIZE_MIN, normalize_size,
};
pub use session::{Session, unblock_handled_signals};
