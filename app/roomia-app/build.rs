//! Embeds the build's git facts for the Settings About page.

include!("../../crates/roomia-core/build_facts.rs");

fn main() {
    emit_git_facts();
}
