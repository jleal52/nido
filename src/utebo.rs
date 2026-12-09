//! Sesiones de Claude Code con utebo/ia (la IA de ia.utebo.info) en vez de una cuenta de Claude,
//! como el script `claude-ia`: su propia configuración (`~/.claude-ia`), el servidor de utebo/ia
//! como API de Anthropic y una clave `sk-utebo-…`.
//!
//! Cada sesión lleva su marca (`Session::provider`) y su modelo.

use serde::{Deserialize, Serialize};

/// De quién es la IA de una sesión de Claude que no usa una cuenta de Claude.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provider {
    /// utebo/ia, con este modelo (`coder`, `glm`…).
    Utebo { model: String },
}
