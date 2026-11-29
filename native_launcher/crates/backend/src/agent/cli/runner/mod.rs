//! One coding-agent turn of a chat (`backend/agent/coding_agents/runner.py`), in parts:
//! `prep` works out what the launch is handed, `checkpoint` saves the reply as it streams
//! and ends the turn, `usage` books what the run used.

pub mod checkpoint;
pub mod prep;
pub mod usage;
