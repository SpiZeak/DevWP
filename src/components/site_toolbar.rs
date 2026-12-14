//! Toolbar above the site list: search, sort and filter in one bar.

use crate::backend::settings;
use crate::components::ui::Icon;
use dioxus::document::eval;
use dioxus::prelude::*;

/// settings.json keys that remember the list's sort and filter.
const SORT_SETTING: &str = "site_list_sort";
const FILTER_SETTING: &str = "site_list_filter";

const SEARCH_INPUT_ID: &str = "site-search";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SortMode {
    Name,
    RecentlyActive,
    LeastActive,
    MostUpdates,
    UnsavedWork,
}

impl SortMode {
    pub const ALL: [SortMode; 5] = [
        SortMode::Name,
        SortMode::RecentlyActive,
        SortMode::LeastActive,
        SortMode::MostUpdates,
        SortMode::UnsavedWork,
    ];

    pub fn id(self) -> &'static str {
        match self {
            SortMode::Name => "name",
            SortMode::RecentlyActive => "recent",
            SortMode::LeastActive => "least-active",
            SortMode::MostUpdates => "updates",
            SortMode::UnsavedWork => "unsaved",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Name => "Name",
            SortMode::RecentlyActive => "Recently active",
            SortMode::LeastActive => "Least recently active",
            SortMode::MostUpdates => "Most WP updates",
            SortMode::UnsavedWork => "Most unsaved git work",
        }
    }

    pub fn from_id(id: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|mode| mode.id() == id)
            .unwrap_or(SortMode::Name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SiteFilter {
    All,
    /// Untouched for 6+ months with clean, pushed git.
    Inactive,
    /// WordPress core, plugin or translation updates available.
    Updates,
    /// Uncommitted files or unpushed commits.
    Unsaved,
}

impl SiteFilter {
    pub const ALL: [SiteFilter; 4] = [
        SiteFilter::All,
        SiteFilter::Inactive,
        SiteFilter::Updates,
        SiteFilter::Unsaved,
    ];

    pub fn id(self) -> &'static str {
        match self {
            SiteFilter::All => "all",
            SiteFilter::Inactive => "inactive",
            SiteFilter::Updates => "updates",
            SiteFilter::Unsaved => "unsaved",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SiteFilter::All => "All sites",
            SiteFilter::Inactive => "Inactive",
            SiteFilter::Updates => "WP updates available",
            SiteFilter::Unsaved => "Unsaved git work",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            SiteFilter::All => "",
            SiteFilter::Inactive => "Untouched for over 6 months with nothing unsaved in git",
            SiteFilter::Updates => "WordPress core, plugin or translation updates available",
            SiteFilter::Unsaved => "Uncommitted files or unpushed commits",
        }
    }

    pub fn from_id(id: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|filter| filter.id() == id)
            .unwrap_or(SiteFilter::All)
    }
}

/// Number of sites each filter would show.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FilterCounts {
    pub all: usize,
    pub inactive: usize,
    pub updates: usize,
    pub unsaved: usize,
}

impl FilterCounts {
    fn get(self, filter: SiteFilter) -> usize {
        match filter {
            SiteFilter::All => self.all,
            SiteFilter::Inactive => self.inactive,
            SiteFilter::Updates => self.updates,
            SiteFilter::Unsaved => self.unsaved,
        }
    }
}

/// Saved sort mode (default: by name).
pub fn saved_sort_mode() -> SortMode {
    settings::get_setting(SORT_SETTING)
        .map(|id| SortMode::from_id(&id))
        .unwrap_or(SortMode::Name)
}

/// Saved filter (default: all sites).
pub fn saved_filter() -> SiteFilter {
    settings::get_setting(FILTER_SETTING)
        .map(|id| SiteFilter::from_id(&id))
        .unwrap_or(SiteFilter::All)
}

/// Remember the list's sort mode for the next launch.
pub fn save_sort_mode(mode: SortMode) {
    save_in_background(SORT_SETTING, mode.id());
}

/// Remember the list's filter for the next launch.
pub fn save_filter(filter: SiteFilter) {
    save_in_background(FILTER_SETTING, filter.id());
}

fn save_in_background(key: &'static str, value: &'static str) {
    spawn(async move {
        let result = tokio::task::spawn_blocking(move || settings::save_setting(key, value)).await;
        if let Ok(outcome) = result {
            if !outcome.success {
                tracing::warn!("{}: {}", outcome.message, outcome.error.unwrap_or_default());
            }
        }
    });
}

/// `/` (outside text fields) and Ctrl/Cmd+F focus the search field, unless a
/// modal is open. Installed once per window.
const SEARCH_SHORTCUTS_JS: &str = r#"
if (!window.__devwpSearchShortcuts) {
  window.__devwpSearchShortcuts = true;
  document.addEventListener('keydown', (e) => {
    const input = document.getElementById('site-search');
    if (!input || document.querySelector('[role="dialog"]')) return;
    const t = e.target;
    const typing = t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable);
    const slash = e.key === '/' && !typing && !e.ctrlKey && !e.metaKey && !e.altKey;
    const find = (e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 'f';
    if (slash || find) {
      e.preventDefault();
      input.focus();
      input.select();
    }
  });
}
"#;

/// One option in a [`ToolbarMenu`].
#[derive(Debug, Clone, PartialEq)]
struct MenuOption {
    id: &'static str,
    label: &'static str,
    hint: &'static str,
    count: Option<usize>,
}

/// Search field, sort menu and filter menu in one bar.
#[component]
pub fn SiteToolbar(
    query: String,
    on_query: EventHandler<String>,
    sort: SortMode,
    on_sort: EventHandler<SortMode>,
    filter: SiteFilter,
    on_filter: EventHandler<SiteFilter>,
    counts: FilterCounts,
) -> Element {
    use_hook(|| {
        let _ = eval(SEARCH_SHORTCUTS_JS);
    });

    let sort_options: Vec<MenuOption> = SortMode::ALL
        .into_iter()
        .map(|mode| MenuOption {
            id: mode.id(),
            label: mode.label(),
            hint: "",
            count: None,
        })
        .collect();
    let filter_options: Vec<MenuOption> = SiteFilter::ALL
        .into_iter()
        .map(|f| MenuOption {
            id: f.id(),
            label: f.label(),
            hint: f.hint(),
            count: Some(counts.get(f)),
        })
        .collect();
    let filter_active = filter != SiteFilter::All;
    let filter_icon = if filter_active {
        "\u{f0232}"
    } else {
        "\u{f0233}"
    };
    let filter_label = if filter_active {
        filter.label()
    } else {
        "Filter"
    };

    rsx! {
        div { class: "flex items-stretch bg-sunken mb-4 border border-border focus-within:border-accent rounded-md h-9 transition-colors",
            div { class: "relative flex-1 min-w-0",
                Icon { content: "\u{f0349}", class: "top-1/2 left-3 absolute text-muted text-lg -translate-y-1/2 pointer-events-none" }
                input {
                    id: SEARCH_INPUT_ID,
                    "type": "text",
                    value: "{query}",
                    "aria-label": "Search sites by name, path or URL",
                    title: "Search by name, path or URL (/ or Ctrl+F)",
                    placeholder: "Search sites…",
                    class: "peer bg-transparent pr-9 pl-9 rounded-l-md focus:outline-none w-full h-full text-seasalt text-sm placeholder:text-faint",
                    oninput: move |ev| on_query.call(ev.value()),
                    onkeydown: move |ev: KeyboardEvent| {
                        if ev.key() == Key::Named(NamedKey::Escape) {
                            ev.prevent_default();
                            if query.is_empty() {
                                let _ = eval("document.getElementById('site-search')?.blur();");
                            } else {
                                on_query.call(String::new());
                            }
                        }
                    },
                }
                if query.is_empty() {
                    kbd { class: "top-1/2 right-2.5 absolute px-1.5 border border-border rounded font-mono text-faint text-xs -translate-y-1/2 pointer-events-none peer-focus:hidden",
                        "/"
                    }
                } else {
                    button {
                        class: "top-1/2 right-2.5 absolute text-muted hover:text-seasalt transition-colors -translate-y-1/2 cursor-pointer",
                        title: "Clear search (Esc)",
                        "type": "button",
                        onclick: move |_| on_query.call(String::new()),
                        Icon { content: "\u{f0156}", class: "text-lg" }
                    }
                }
            }
            div { class: "self-center bg-border w-px h-5" }
            ToolbarMenu {
                aria_label: "Sort sites",
                icon: "\u{f04ba}",
                label: sort.label(),
                highlighted: false,
                options: sort_options,
                selected: sort.id(),
                on_select: move |id: &'static str| on_sort.call(SortMode::from_id(id)),
            }
            div { class: "self-center bg-border w-px h-5" }
            ToolbarMenu {
                aria_label: "Filter sites",
                icon: filter_icon,
                label: filter_label,
                highlighted: filter_active,
                options: filter_options,
                selected: filter.id(),
                on_select: move |id: &'static str| on_filter.call(SiteFilter::from_id(id)),
            }
        }
    }
}

/// Toolbar button that opens a single-choice menu. Closes on selection, a
/// click outside or Escape.
#[component]
fn ToolbarMenu(
    aria_label: &'static str,
    icon: &'static str,
    label: &'static str,
    highlighted: bool,
    options: Vec<MenuOption>,
    selected: &'static str,
    on_select: EventHandler<&'static str>,
) -> Element {
    let mut open = use_signal(|| false);
    let is_open = open();
    let button_color = if highlighted {
        "text-accent"
    } else {
        "text-muted hover:text-seasalt"
    };

    rsx! {
        div {
            class: "relative shrink-0",
            onkeydown: move |ev: KeyboardEvent| {
                if ev.key() == Key::Named(NamedKey::Escape) && open() {
                    ev.stop_propagation();
                    open.set(false);
                }
            },
            button {
                "type": "button",
                class: "flex items-center gap-1.5 px-3 h-full text-sm whitespace-nowrap transition-colors cursor-pointer {button_color}",
                "aria-label": aria_label,
                "aria-haspopup": "listbox",
                "aria-expanded": if is_open { "true" } else { "false" },
                title: aria_label,
                onclick: move |_| open.toggle(),
                Icon { content: icon, class: "text-base" }
                span { "{label}" }
                Icon { content: "\u{f0140}", class: "text-faint text-base" }
            }
            if is_open {
                // Transparent backdrop: a click anywhere else closes the menu.
                div {
                    class: "z-30 fixed inset-0",
                    onclick: move |_| open.set(false),
                }
                ul {
                    class: "top-full right-0 z-40 absolute bg-raised shadow-lg mt-1 py-1 border border-border rounded-md min-w-56 animate-fade-in",
                    role: "listbox",
                    "aria-label": aria_label,
                    for option in options.iter().cloned() {
                        li { key: "{option.id}",
                            button {
                                "type": "button",
                                role: "option",
                                "aria-selected": if option.id == selected { "true" } else { "false" },
                                title: option.hint,
                                class: "flex items-center gap-2 hover:bg-sunken px-3 py-1.5 w-full text-left text-sm transition-colors cursor-pointer",
                                onclick: move |_| {
                                    open.set(false);
                                    on_select.call(option.id);
                                },
                                span { class: "w-4 text-accent",
                                    if option.id == selected {
                                        Icon { content: "\u{f012c}", class: "text-base" }
                                    }
                                }
                                span {
                                    class: if option.id == selected { "flex-1 text-seasalt" } else { "flex-1 text-muted" },
                                    "{option.label}"
                                }
                                if let Some(count) = option.count {
                                    span { class: if count > 0 { "font-mono text-seasalt text-xs" } else { "font-mono text-faint text-xs" },
                                        "{count}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FilterCounts, SiteFilter, SortMode};

    #[test]
    fn ids_round_trip_and_unknown_ids_fall_back() {
        for mode in SortMode::ALL {
            assert_eq!(SortMode::from_id(mode.id()), mode);
        }
        assert_eq!(SortMode::from_id("bogus"), SortMode::Name);
        for filter in SiteFilter::ALL {
            assert_eq!(SiteFilter::from_id(filter.id()), filter);
        }
        assert_eq!(SiteFilter::from_id("bogus"), SiteFilter::All);
    }

    #[test]
    fn filter_counts_map_to_filters() {
        let counts = FilterCounts {
            all: 27,
            inactive: 6,
            updates: 12,
            unsaved: 7,
        };
        let got: Vec<usize> = SiteFilter::ALL.map(|f| counts.get(f)).into();
        assert_eq!(got, [27, 6, 12, 7]);
    }
}
