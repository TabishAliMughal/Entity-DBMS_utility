//! Right-click menus list what is used most first; Settings can pin, hide and reset entries.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::{App, BorrowAppContext as _, Global};
use serde::{Deserialize, Serialize};

use crate::data;

const FILE: &str = "menus.toml";

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Menus {
    /// Off keeps the built-in order.
    pub by_use: bool,
    /// How often each entry has been chosen, by its label.
    pub used: BTreeMap<String, u32>,
    /// Entries that stay at the top, in any order of use.
    pub pinned: BTreeSet<String>,
    pub hidden: BTreeSet<String>,
}

impl Default for Menus {
    fn default() -> Self {
        Self { by_use: true, used: BTreeMap::new(), pinned: BTreeSet::new(), hidden: BTreeSet::new() }
    }
}

impl Global for Menus {}

impl Menus {
    /// The entries to show, in order. Ties keep the built-in order.
    pub fn arrange<T>(&self, mut entries: Vec<T>, label: impl Fn(&T) -> &str) -> Vec<T> {
        entries.retain(|e| !self.hidden.contains(label(e)));
        entries.sort_by_key(|e| {
            let used = if self.by_use { self.used.get(label(e)).copied().unwrap_or(0) } else { 0 };
            (!self.pinned.contains(label(e)), Reverse(used))
        });
        entries
    }
}

pub fn load(cx: &mut App) {
    cx.set_global(data::load::<Menus>(FILE));
}

/// Changes the settings and writes them down.
pub fn change(cx: &mut App, change: impl FnOnce(&mut Menus)) {
    cx.update_global::<Menus, _>(|menus, _| {
        change(menus);
        data::save(FILE, menus);
    });
}

pub fn used(label: &str, cx: &mut App) {
    change(cx, |menus| *menus.used.entry(label.to_owned()).or_default() += 1);
}

pub fn arrange<T>(entries: Vec<T>, label: impl Fn(&T) -> &str, cx: &App) -> Vec<T> {
    cx.global::<Menus>().arrange(entries, label)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::Menus;

    #[test]
    fn pinned_then_most_used_then_as_written() {
        let mut menus = Menus::default();
        menus.used.insert("c".into(), 5);
        menus.used.insert("b".into(), 2);
        menus.pinned.insert("d".into());
        menus.hidden.insert("a".into());
        let order = |menus: &Menus| menus.arrange(vec!["a", "b", "c", "d", "e"], |s| s);
        assert_eq!(order(&menus), ["d", "c", "b", "e"]);
        menus.by_use = false;
        assert_eq!(order(&menus), ["d", "b", "c", "e"]);
    }
}
