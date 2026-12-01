//! Antigravity (`agy` CLI) direct-CLI backend.
//!
//! Process model: ONE agy process per turn. agy has no `--input-format` (its
//! flag set is validated by Go's `flag` package, so an unknown flag is a hard
//! error — verified), which rules out the persistent-stdin FIFO shape the
//! claude lane uses. Multi-turn continuity comes from `--conversation <id>`,
//! which agy resumes from its own on-disk conversation store.
//!
//! Wire shapes here are verified against captured samples in
//! `~/aion/protocols/samples/antigravity-cli/1.1.8/`.

mod argv;
/// i18n key for the "some steps in this turn did not take effect" notice,
/// interpolating `{{count}}`. agy-specific: no other backend reports steps that
/// silently failed while the turn still ends in success.
pub(crate) const CODE_STEPS_FAILED: &str = "ANTIGRAVITY_STEPS_FAILED";
/// i18n key for the "the connection dropped after the reply was complete"
/// notice, interpolating `{{detail}}` (agy's own error line).
pub(crate) const CODE_DISCONNECTED_AFTER_REPLY: &str = "ANTIGRAVITY_DISCONNECTED_AFTER_REPLY";
/// i18n key for "the reply is written but agy is waiting for a background
/// command to end before it shows anything", interpolating `{{command}}` and
/// `{{count}}`.
pub(crate) const CODE_WAITING_ON_BACKGROUND: &str = "ANTIGRAVITY_WAITING_ON_BACKGROUND";
/// i18n key for "agy ended the turn at its time limit", interpolating
/// `{{limit}}` and `{{detail}}` (agy's own line, naming any command it stopped).
pub(crate) const CODE_TURN_TIME_LIMIT: &str = "ANTIGRAVITY_TURN_TIME_LIMIT";

mod background;
mod conn;
mod models;
mod permission_policy;
mod skills;
mod title;
mod translate;
mod wire;

pub use conn::{AntigravityConnection, AntigravitySessionBackend, antigravity_capabilities};
pub use models::{drop_retired_agy_models, is_retired_agy_model};
