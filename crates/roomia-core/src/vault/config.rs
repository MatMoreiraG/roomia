//! The [vault] settings read from room.toml.

use super::Vault;

/// The covered share `roomia vault coverage --strict` demands: `[vault] min_coverage` in
/// `<room>/room.toml`, 0.95 when unset, unreadable or outside 0.0 to 1.0.
impl Vault {
    pub fn min_coverage(&self) -> f64 {
        let room = self.root.parent().unwrap_or(&self.root);
        let Ok(text) = std::fs::read_to_string(room.join("room.toml")) else {
            return 0.95;
        };
        let Ok(table) = toml::from_str::<toml::Table>(&text) else {
            return 0.95;
        };
        table
            .get("vault")
            .and_then(|vault| vault.get("min_coverage"))
            .and_then(toml::Value::as_float)
            .filter(|min| (0.0..=1.0).contains(min))
            .unwrap_or(0.95)
    }
}
