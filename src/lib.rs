//! Minimalist, local-first todo dependency graph (DAG) manager for humans and AI coding agents.
//! Each todo is a Markdown file with YAML frontmatter inside `.agents/todograph/`.

pub mod cli;
pub mod dag;
pub mod live;
mod lock;
pub mod mcp;
pub mod model;
pub mod parser;
pub mod store;
pub mod watcher;
pub mod workspace;
