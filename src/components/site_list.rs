use crate::backend::activity::{self, SiteActivity};
use crate::backend::site::{self, Site, SiteCreateRequest, SiteStatus, SiteUpdateRequest};
use crate::backend::system;
use crate::backend::utils::NotificationType;
use crate::backend::wp_cli::WpUpdateCheck;
use crate::components::transfer::{
    is_site_archive, start_database_dump, start_site_export, start_site_export_then_delete,
    start_site_import,
};
use crate::components::ui::{Icon, Spinner};
use crate::components::{
    check_run_progress, stack_ready, start_wp_update_checks, ComposerModal, CreateSiteModal,
    EditSiteData, EditSiteModal, SiteInfo, SiteItem, WpCliModal,
};
use crate::state;
use dioxus::prelude::*;
use futures_util::stream::{self, StreamExt};
use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::SystemTime;

/// Re-fetch sites from disk and update the global signal.
async fn refresh_sites() {
    let sites = tokio::task::spawn_blocking(site::get_sites)
        .await
        .unwrap_or_default();
    state::set_sites(sites);
}

/// Scan last activity for `targets` (`(name, path)` pairs) in the
/// background, a few sites at a time, publishing each result as it lands.
async fn refresh_activity(targets: Vec<(String, String)>) {
    let names: Vec<String> = targets.iter().map(|(name, _)| name.clone()).collect();
    state::retain_site_activity(&names);
    stream::iter(targets)
        .map(|(name, path)| async move {
            let result =
                tokio::task::spawn_blocking(move || activity::site_activity(Path::new(&path)))
                    .await;
            (name, result)
        })
        .buffer_unordered(4)
        .for_each(|(name, result)| async move {
            if let Ok(found) = result {
                state::set_site_activity(name, found);
            }
        })
        .await;
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SortMode {
    Name,
    RecentlyActive,
    LeastActive,
    MostUpdates,
    UnsavedWork,
}

impl SortMode {
    const ALL: [SortMode; 5] = [
        SortMode::Name,
        SortMode::RecentlyActive,
        SortMode::LeastActive,
        SortMode::MostUpdates,
        SortMode::UnsavedWork,
    ];

    fn id(self) -> &'static str {
        match self {
            SortMode::Name => "name",
            SortMode::RecentlyActive => "recent",
            SortMode::LeastActive => "least-active",
            SortMode::MostUpdates => "updates",
            SortMode::UnsavedWork => "unsaved",
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortMode::Name => "Name",
            SortMode::RecentlyActive => "Recently active",
            SortMode::LeastActive => "Least recently active",
            SortMode::MostUpdates => "Most WP updates",
            SortMode::UnsavedWork => "Most unsaved git work",
        }
    }

    fn from_id(id: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|mode| mode.id() == id)
            .unwrap_or(SortMode::Name)
    }
}

/// Order two settled sites for `mode`, ties broken by name. Sites whose
/// scan or update check has not produced a result yet sort last in every mode.
fn compare_sites(
    mode: SortMode,
    activity: &HashMap<String, SiteActivity>,
    updates: &HashMap<String, WpUpdateCheck>,
    a: &Site,
    b: &Site,
) -> Ordering {
    let by_mode = match mode {
        SortMode::Name => Ordering::Equal,
        SortMode::RecentlyActive => {
            // Newest first; sites with no readable files after dated ones.
            let key = |s: &Site| match activity.get(&s.name) {
                Some(found) => (false, Reverse(found.last_active())),
                None => (true, Reverse(None)),
            };
            key(a).cmp(&key(b))
        }
        SortMode::LeastActive => {
            // Oldest first; sites with no readable files are the oldest.
            let key = |s: &Site| match activity.get(&s.name) {
                Some(found) => (false, found.last_active()),
                None => (true, None),
            };
            key(a).cmp(&key(b))
        }
        SortMode::MostUpdates => {
            let key = |s: &Site| match updates.get(&s.name) {
                Some(WpUpdateCheck::Done(found)) => (false, Reverse(found.total())),
                _ => (true, Reverse(0)),
            };
            key(a).cmp(&key(b))
        }
        SortMode::UnsavedWork => {
            // Sites that are not git repositories have nothing to count.
            let key = |s: &Site| match activity.get(&s.name).filter(|found| found.git.is_some()) {
                Some(found) => (false, Reverse(found.unsaved_work_count())),
                None => (true, Reverse(0)),
            };
            key(a).cmp(&key(b))
        }
    };
    by_mode.then_with(|| a.name.cmp(&b.name))
}

/// Class for one segment of a segmented toggle.
fn segment_class(active: bool) -> &'static str {
    if active {
        "bg-raised px-3 py-1 rounded text-seasalt text-sm whitespace-nowrap transition-colors cursor-pointer"
    } else {
        "bg-transparent px-3 py-1 rounded text-muted hover:text-seasalt text-sm whitespace-nowrap transition-colors cursor-pointer"
    }
}

fn confirm_delete(name: &str) -> bool {
    rfd::MessageDialog::new()
        .set_title("Delete Site")
        .set_description(format!("Are you sure you want to delete the site {name}?"))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        == rfd::MessageDialogResult::Yes
}

/// Delete `site` on a blocking task, then refresh the list.
fn spawn_delete(site: Site) {
    spawn(async move {
        let result = tokio::task::spawn_blocking(move || site::delete_site(site)).await;
        if unwrap_task_result(result, "Failed to delete site").is_some() {
            refresh_sites().await;
        }
    });
}

/// Handle the error arms of a `Result<Result<T, E>, JoinError>` by pushing a
/// notification. Returns `Some(inner)` on success, `None` on any error.
fn unwrap_task_result<T, E: std::fmt::Display>(
    result: Result<Result<T, E>, tokio::task::JoinError>,
    error_context: &str,
) -> Option<T> {
    match result {
        Ok(Ok(inner)) => Some(inner),
        Ok(Err(e)) => {
            state::push_notification(NotificationType::Error, format!("{error_context}: {e}"));
            None
        }
        Err(e) => {
            state::push_notification(
                NotificationType::Error,
                format!("{error_context}: task error: {e}"),
            );
            None
        }
    }
}

#[component]
pub fn SiteList() -> Element {
    let mut create_open = use_signal(|| false);
    let mut composer_site = use_signal(|| None::<Rc<Site>>);
    let mut wp_cli_site = use_signal(|| None::<Rc<Site>>);
    let mut edit_site_site = use_signal(|| None::<Rc<Site>>);
    let mut selected_site = use_signal(|| None::<Rc<Site>>);
    let mut search_query = use_signal(String::new);
    let mut sort_mode = use_signal(|| SortMode::Name);
    let mut inactive_only = use_signal(|| false);

    let fetch_sites = move || {
        state::set_sites_loading(true);
        spawn(async move {
            refresh_sites().await;
            state::set_sites_loading(false);
        });
    };

    // Fetch sites on mount.
    use_effect(move || {
        fetch_sites();
    });

    // Only the (name, path) pairs drive the activity scan, so inserting a
    // provisioning placeholder or editing aliases does not trigger a rescan.
    let activity_targets = use_memo(move || {
        state::sites()
            .iter()
            .filter(|s| s.status != SiteStatus::Provisioning)
            .map(|s| (s.name.clone(), s.path.clone()))
            .collect::<Vec<_>>()
    });
    use_effect(move || {
        let targets = activity_targets();
        spawn(refresh_activity(targets));
    });

    // WordPress update checks start on their own once WP-CLI can run: for
    // every site without a result when the stack comes up or the site set
    // changes (failed checks are retried then too).
    let wp_stack_ready = use_memo(move || stack_ready(&state::containers()));
    let update_targets = use_memo(move || {
        state::sites()
            .iter()
            .filter(|s| s.status != SiteStatus::Provisioning)
            .cloned()
            .collect::<Vec<Site>>()
    });
    use_effect(move || {
        let targets = update_targets();
        if wp_stack_ready() {
            start_wp_update_checks(targets);
        }
    });

    // Wrap each Site in an Rc once per signal change; every render below only
    // bumps refcounts instead of deep-copying the whole site list.
    let sites = use_memo(move || {
        state::sites()
            .iter()
            .map(|s| Rc::new(s.clone()))
            .collect::<Vec<Rc<Site>>>()
    });

    let loading = state::sites_loading();
    let query = search_query.read().clone();
    let selected = selected_site.read().clone();

    let activity_map = state::site_activity().clone();
    let updates_map = state::wp_updates().clone();
    let now = SystemTime::now();
    let is_removable = |s: &Site| {
        activity_map
            .get(&s.name)
            .is_some_and(|a| a.is_removable(now))
    };
    let removable_count = sites.read().iter().filter(|s| is_removable(s)).count();
    let sort = *sort_mode.read();
    let only_inactive = *inactive_only.read();

    let q = query.trim().to_lowercase();
    let mut filtered_sites: Vec<Rc<Site>> = sites
        .read()
        .iter()
        .filter(|s| {
            q.is_empty()
                || s.name.to_lowercase().contains(&q)
                || s.path.to_lowercase().contains(&q)
                || s.url.to_lowercase().contains(&q)
        })
        .filter(|s| !only_inactive || is_removable(s))
        .cloned()
        .collect();
    // Provisioning placeholders stay on top so a new site is visible at once.
    filtered_sites.sort_by(|a, b| {
        let settled = |s: &Site| s.status != SiteStatus::Provisioning;
        settled(a)
            .cmp(&settled(b))
            .then_with(|| compare_sites(sort, &activity_map, &updates_map, a, b))
    });
    let is_filtering = !q.is_empty() || only_inactive;
    let update_run = check_run_progress(&updates_map);
    let selected_updates = selected
        .as_ref()
        .and_then(|s| updates_map.get(&s.name).cloned());
    let selected_activity = selected
        .as_ref()
        .and_then(|s| activity_map.get(&s.name).cloned());

    let handle_submit_new_site = move |data: SiteCreateRequest| {
        let domain = data.domain.clone();
        // Optimistically insert a provisioning entry.
        {
            let mut sig = *state::sites_signal();
            let mut sites = sig.write();
            sites.retain(|s| !(s.name == domain && s.status == SiteStatus::Provisioning));
            sites.insert(
                0,
                Site {
                    name: domain.clone(),
                    path: format!("www/{domain}"),
                    url: format!("https://{domain}"),
                    status: SiteStatus::Provisioning,
                    aliases: None,
                    web_root: None,
                    multisite: None,
                    php_worker: None,
                },
            );
        }
        // Hide the modal while provisioning runs — the list's provisioning
        // entry (and the failure notification, if any) take over from here.
        // Closing unmounts the modal, so its `submitting` latch resets.
        *create_open.write() = false;
        spawn(async move {
            let result = tokio::task::spawn_blocking(move || site::create_site(data)).await;
            if unwrap_task_result(result, &format!("Provisioning failed for {domain}")).is_some() {
                refresh_sites().await;
                let _ = system::open_external(&format!("https://{domain}"));
            }
        });
    };

    let handle_export_site = EventHandler::new(move |s: Rc<Site>| {
        // rfd must run on the UI thread; the export itself goes to a
        // blocking task with the chosen destination.
        let site = (*s).clone();
        let dest = rfd::FileDialog::new()
            .set_title("Export Site")
            .set_file_name(format!("{}.tar.xz", site.name))
            .add_filter("DevWP site archive", &["tar.xz"])
            .save_file();
        if let Some(dest) = dest {
            start_site_export(site, dest);
        }
    });

    let handle_dump_database = EventHandler::new(move |s: Rc<Site>| {
        // rfd must run on the UI thread; the dump itself goes to a
        // blocking task with the chosen destination.
        let site = (*s).clone();
        let dest = rfd::FileDialog::new()
            .set_title("Dump Database")
            .set_file_name(format!("{}.sql", site.name))
            .add_filter("SQL dump", &["sql"])
            .save_file();
        if let Some(dest) = dest {
            start_database_dump(site, dest);
        }
    });

    let handle_import_site = move || {
        let archive = rfd::FileDialog::new()
            .set_title("Import Site")
            .add_filter("DevWP site archive", &["tar.xz"])
            .pick_file();
        match archive {
            Some(path) if is_site_archive(&path) => start_site_import(path),
            Some(_) => state::push_notification(
                NotificationType::Error,
                "Not a DevWP site archive (expected a .tar.xz file)",
            ),
            None => {}
        }
    };

    rsx! {
        div { class: "w-full",
            div { class: "flex justify-between items-center mb-6 w-full",
                div { class: "flex items-center gap-2.5",
                    h3 { class: "font-semibold text-seasalt text-lg", "Sites" }
                    if !sites.read().is_empty() {
                        span { class: "bg-sunken px-2.5 py-0.5 rounded-full text-muted text-xs",
                            if is_filtering {
                                "{filtered_sites.len()}/{sites.read().len()}"
                            } else {
                                "{sites.read().len()}"
                            }
                        }
                    }
                    if let Some((finished, total)) = update_run {
                        div {
                            class: "flex items-center gap-2 text-faint text-xs",
                            title: "Checking WordPress updates: {finished} of {total} sites done",
                            Spinner { svg_class: "size-3" }
                            span { class: "font-mono", "WP updates {finished}/{total}" }
                            div { class: "bg-sunken rounded-full w-16 h-1 overflow-hidden",
                                div {
                                    class: "bg-accent h-full transition-all duration-500",
                                    style: "width: {finished * 100 / total.max(1)}%",
                                }
                            }
                        }
                    }
                }
                div { class: "flex items-center gap-2",
                    button {
                        class: "flex justify-center items-center bg-transparent hover:bg-raised border border-border rounded-md size-9 text-muted hover:text-seasalt transition-colors cursor-pointer",
                        title: "Import a site from a .tar.xz archive (or drop one on the window)",
                        "type": "button",
                        onclick: move |_| handle_import_site(),
                        Icon { content: "\u{f0120}", class: "text-lg" }
                    }
                    button {
                        class: "flex justify-center items-center bg-accent hover:bg-accent-hover disabled:opacity-40 rounded-md size-9 text-on-accent transition-colors cursor-pointer disabled:cursor-not-allowed",
                        title: "Create a new site",
                        "type": "button",
                        onclick: move |_| {
                            *create_open.write() = true;
                        },
                        Icon { content: "\u{f067}", class: "text-lg" }
                    }
                }
            }
            if let Some(site) = selected {
                SiteInfo {
                    site: site,
                    on_back: move |_| {
                        *selected_site.write() = None;
                    },
                    on_open_url: move |url: String| {
                        let _ = system::open_external(&url);
                    },
                    on_composer_update: move |s: Rc<Site>| {
                        *composer_site.write() = Some(s);
                    },
                    on_open_wp_cli: move |s: Rc<Site>| {
                        *wp_cli_site.write() = Some(s);
                    },
                    on_edit_site: move |s: Rc<Site>| {
                        *edit_site_site.write() = Some(s);
                    },
                    on_export_site: handle_export_site.clone(),
                    on_dump_database: handle_dump_database.clone(),
                    activity: selected_activity,
                    updates: selected_updates,
                    on_delete: move |s: Rc<Site>| {
                        if confirm_delete(&s.name) {
                            *selected_site.write() = None;
                            spawn_delete((*s).clone());
                        }
                    },
                    on_export_and_delete: move |s: Rc<Site>| {
                        // rfd must run on the UI thread.
                        let site = (*s).clone();
                        let Some(dest) = rfd::FileDialog::new()
                            .set_title("Export Site Before Deleting")
                            .set_file_name(format!("{}.tar.xz", site.name))
                            .add_filter("DevWP site archive", &["tar.xz"])
                            .save_file()
                        else {
                            return;
                        };
                        let confirmed = rfd::MessageDialog::new()
                            .set_title("Export & Delete Site")
                            .set_description(format!(
                                "Export {} to {} and then delete it?\n\nThe site is only deleted if the export succeeds.",
                                site.name,
                                dest.display()
                            ))
                            .set_buttons(rfd::MessageButtons::YesNo)
                            .show();
                        if confirmed == rfd::MessageDialogResult::Yes {
                            *selected_site.write() = None;
                            start_site_export_then_delete(site, dest);
                        }
                    },
                }
            } else {
                { rsx! {
                    if !sites.read().is_empty() {
                        div { class: "flex items-center gap-2 mb-4",
                            div { class: "relative flex-1 min-w-0",
                                Icon { content: "\u{f0349}", class: "top-1/2 left-3 absolute text-muted text-lg -translate-y-1/2 transform" }
                                input {
                                    "type": "text",
                                    value: {query.clone()},
                                    "aria-label": "Search sites",
                                    placeholder: "Search sites by name, path, or URL...",
                                    class: "bg-sunken py-2 pr-4 pl-9 border border-border focus:border-accent rounded-md focus:outline-none w-full text-seasalt transition-colors placeholder:text-faint",
                                    oninput: move |ev| {
                                        *search_query.write() = ev.value();
                                    },
                                }
                                if !query.is_empty() {
                                    button {
                                        class: "top-1/2 right-3 absolute text-muted hover:text-seasalt transition-colors -translate-y-1/2 transform",
                                        title: "Clear search",
                                        "type": "button",
                                        onclick: move |_| {
                                            *search_query.write() = String::new();
                                        },
                                        Icon { content: "\u{f0156}", class: "text-lg" }
                                    }
                                }
                            }
                            select {
                                class: "bg-sunken px-2 py-1.5 border border-border focus:border-accent rounded-md focus:outline-none text-seasalt text-sm transition-colors cursor-pointer shrink-0",
                                "aria-label": "Sort sites",
                                title: "Sort sites",
                                onchange: move |ev| *sort_mode.write() = SortMode::from_id(&ev.value()),
                                for mode in SortMode::ALL {
                                    option {
                                        key: "{mode.id()}",
                                        value: mode.id(),
                                        selected: mode == sort,
                                        {mode.label()}
                                    }
                                }
                            }
                            div {
                                class: "flex gap-0.5 bg-sunken p-0.5 border border-border rounded-md shrink-0",
                                role: "group",
                                "aria-label": "Filter sites",
                                button {
                                    "type": "button",
                                    class: segment_class(!only_inactive),
                                    onclick: move |_| *inactive_only.write() = false,
                                    "All"
                                }
                                button {
                                    "type": "button",
                                    class: segment_class(only_inactive),
                                    title: "Sites untouched for over 6 months with nothing unsaved in git",
                                    onclick: move |_| *inactive_only.write() = true,
                                    "Inactive "
                                    span { class: if removable_count > 0 { "text-crimson" } else { "text-faint" }, "{removable_count}" }
                                }
                            }
                        }
                    }
                    div { class: "relative",
                        div { class: "bg-surface border border-border rounded-lg overflow-hidden",
                            ul { class: "overflow-y-auto scrollbar-hide max-h-[calc(100vh-14rem)] divide-y divide-border",
                                if loading {
                                    li { class: "flex justify-center items-center py-12",
                                        div { class: "flex items-center gap-3",
                                            Spinner { svg_class: "size-6 text-accent" }
                                            span { class: "text-muted text-sm", "Loading sites..." }
                                        }
                                    }
                                } else if filtered_sites.is_empty() {
                                    li { class: "flex flex-col justify-center items-center px-6 py-16 text-center",
                                        Icon { content: Some(if !q.is_empty() { "\u{f0349}" } else if only_inactive { "\u{f0150}" } else { "\u{f0328}" }), class: "text-faint text-3xl" }
                                        h4 { class: "mt-4 mb-1 font-medium text-seasalt text-base",
                                            if !q.is_empty() { "No sites found" } else if only_inactive { "No inactive sites" } else { "No sites yet" }
                                        }
                                        p { class: "max-w-xs text-muted text-sm",
                                            if !q.is_empty() {
                                                "No sites match \"{query}\". Try a different search term."
                                            } else if only_inactive {
                                                "No site has been untouched for over 6 months with nothing unsaved in git."
                                            } else {
                                                "Create your first WordPress development site to get started"
                                            }
                                        }
                                        if !q.is_empty() {
                                            button {
                                                "type": "button",
                                                class: "mt-3 text-accent hover:text-accent-hover text-sm transition-colors cursor-pointer",
                                                onclick: move |_| {
                                                    *search_query.write() = String::new();
                                                },
                                                "Clear search"
                                            }
                                        } else if only_inactive {
                                            button {
                                                "type": "button",
                                                class: "mt-3 text-accent hover:text-accent-hover text-sm transition-colors cursor-pointer",
                                                onclick: move |_| {
                                                    *inactive_only.write() = false;
                                                },
                                                "Show all sites"
                                            }
                                        }
                                    }
                                } else {
                                    for site in filtered_sites.iter() {
                                        SiteItem {
                                            key: "{site.name}",
                                            site: Rc::clone(site),
                                            activity: activity_map.get(&site.name).cloned(),
                                            updates: updates_map.get(&site.name).cloned(),
                                            on_select_site: move |s: Rc<Site>| {
                                                *selected_site.write() = Some(s);
                                            },
                                            on_open_url: move |url: String| {
                                                let _ = system::open_external(&url);
                                            },
                                            on_composer_update: move |s: Rc<Site>| {
                                                *composer_site.write() = Some(s);
                                            },
                                            on_open_wp_cli: move |s: Rc<Site>| {
                                                *wp_cli_site.write() = Some(s);
                                            },
                                            on_edit_site: move |s: Rc<Site>| {
                                                *edit_site_site.write() = Some(s);
                                            },
                                            on_export_site: handle_export_site.clone(),
                                        }
                                    }
                                }
                            }
                        }
                    }
                } }
            }
            // Mounted per-open so the form state initialises fresh each time.
            if *create_open.read() {
                CreateSiteModal {
                    is_open: true,
                    on_close: move |_| {
                        *create_open.write() = false;
                    },
                    on_submit: handle_submit_new_site.clone(),
                }
            }
            if let Some(site) = wp_cli_site.read().clone() {
                WpCliModal {
                    site: site,
                    on_close: move |_| {
                        *wp_cli_site.write() = None;
                    },
                }
            }
            if let Some(site) = composer_site.read().clone() {
                ComposerModal {
                    site: site,
                    on_close: move |_| {
                        *composer_site.write() = None;
                    },
                }
            }
            if let Some(site) = edit_site_site.read().clone() {
                EditSiteModal {
                    site: site,
                    on_close: move |_| {
                        *edit_site_site.write() = None;
                    },
                    on_submit: move |data: EditSiteData| {
                        // Normalize aliases the same way the create flow does
                        // (each token gets a TLD appended when missing).
                        let aliases = site::split_aliases(&data.aliases)
                            .map(site::format_domain)
                            .collect::<Vec<_>>()
                            .join(" ");
                        spawn(async move {
                            let result = tokio::task::spawn_blocking(move || {
                                site::update_site(
                                    data.site,
                                    SiteUpdateRequest {
                                        aliases: Some(aliases),
                                        web_root: Some(data.web_root),
                                        php_worker: Some(data.php_worker),
                                    },
                                )
                            })
                            .await;
                            if unwrap_task_result(result, "Failed to update site").is_some() {
                                *edit_site_site.write() = None;
                                refresh_sites().await;
                            } else {
                                // Close the latched "submitting" modal; the
                                // failure is surfaced as a notification.
                                *edit_site_site.write() = None;
                            }
                        });
                    },
                    on_delete: move |s: Rc<Site>| {
                        if confirm_delete(&s.name) {
                            *edit_site_site.write() = None;
                            // Deref to an owned Site before crossing threads:
                            // Rc handles are not Send.
                            spawn_delete((*s).clone());
                        }
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{compare_sites, SortMode};
    use crate::backend::activity::{GitActivity, SiteActivity};
    use crate::backend::site::{Site, SiteStatus};
    use crate::backend::wp_cli::{PluginUpdate, WpUpdateCheck, WpUpdates};
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    fn site(name: &str) -> Site {
        Site {
            name: name.to_string(),
            path: format!("/www/{name}"),
            url: format!("https://{name}"),
            status: SiteStatus::Active,
            aliases: None,
            web_root: None,
            multisite: None,
            php_worker: None,
        }
    }

    fn activity(days_ago: Option<u64>, unsaved: Option<usize>) -> SiteActivity {
        SiteActivity {
            last_modified: days_ago
                .map(|d| SystemTime::UNIX_EPOCH + Duration::from_secs((1000 - d) * 86_400)),
            git: unsaved.map(|n| GitActivity {
                last_commit: None,
                uncommitted: n,
                unpushed: Some(0),
            }),
        }
    }

    fn updates(plugins: usize) -> WpUpdateCheck {
        WpUpdateCheck::Done(WpUpdates {
            version: "6.8".to_string(),
            core: Vec::new(),
            plugins: (0..plugins)
                .map(|i| PluginUpdate {
                    name: format!("p{i}"),
                    version: "1".to_string(),
                    update: "2".to_string(),
                })
                .collect(),
            translations: Vec::new(),
        })
    }

    fn sorted(
        mode: SortMode,
        activity: &HashMap<String, SiteActivity>,
        updates: &HashMap<String, WpUpdateCheck>,
    ) -> Vec<String> {
        let mut sites: Vec<Site> = ["a", "b", "c", "d"].map(site).into();
        sites.sort_by(|x, y| compare_sites(mode, activity, updates, x, y));
        sites.into_iter().map(|s| s.name).collect()
    }

    #[test]
    fn sort_modes_order_sites_and_put_unknowns_last() {
        let activity: HashMap<String, SiteActivity> = [
            ("a", activity(Some(10), Some(0))),
            ("b", activity(None, None)),
            ("c", activity(Some(400), Some(5))),
        ]
        .map(|(n, a)| (n.to_string(), a))
        .into();
        let updates: HashMap<String, WpUpdateCheck> = [
            ("a", updates(1)),
            ("b", WpUpdateCheck::Queued),
            ("c", updates(0)),
            ("d", updates(3)),
        ]
        .map(|(n, u)| (n.to_string(), u))
        .into();

        assert_eq!(
            sorted(SortMode::Name, &activity, &updates),
            ["a", "b", "c", "d"]
        );
        assert_eq!(
            sorted(SortMode::RecentlyActive, &activity, &updates),
            ["a", "c", "b", "d"]
        );
        assert_eq!(
            sorted(SortMode::LeastActive, &activity, &updates),
            ["b", "c", "a", "d"]
        );
        assert_eq!(
            sorted(SortMode::MostUpdates, &activity, &updates),
            ["d", "a", "c", "b"]
        );
        assert_eq!(
            sorted(SortMode::UnsavedWork, &activity, &updates),
            ["c", "a", "b", "d"]
        );
    }

    #[test]
    fn sort_mode_ids_round_trip() {
        for mode in SortMode::ALL {
            assert_eq!(SortMode::from_id(mode.id()), mode);
        }
        assert_eq!(SortMode::from_id("bogus"), SortMode::Name);
    }
}
