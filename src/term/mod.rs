//! The terminal side: raw mode and output, Kitty graphics over shared memory, and
//! the input stream. The output and graphics code follows rexsim's
//! (src/terminal/term.rs, src/terminal/kitty.rs; MIT, see THIRD_PARTY_NOTICES).

pub mod events;
pub mod input;
pub mod kitty;
pub mod tty;
