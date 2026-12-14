use crate::backend::activity::{format_age_short, format_date, SiteActivity, Staleness};
use crate::backend::site::{Site, SiteStatus};
use crate::backend::wp_cli::WpUpdateCheck;
use crate::components::ui::{Icon, Spinner};
use crate::components::wp_updates::WpUpdatesBadge;
use dioxus::prelude::*;
use std::rc::Rc;

#[component]
pub fn SiteItem(
    site: Rc<Site>,
    /// `None` while the background activity scan is still running.
    activity: Option<SiteActivity>,
    /// Latest WordPress update check, if one has run.
    updates: Option<WpUpdateCheck>,
    on_open_url: EventHandler<String>,
    on_composer_update: EventHandler<Rc<Site>>,
    on_open_wp_cli: EventHandler<Rc<Site>>,
    on_edit_site: EventHandler<Rc<Site>>,
    on_export_site: EventHandler<Rc<Site>>,
    on_select_site: EventHandler<Rc<Site>>,
) -> Element {
    let is_provisioning = site.status == SiteStatus::Provisioning;

    // `Rc::clone` bumps a refcount; the `Site` data itself is shared, never
    // deep-copied per render.
    let site_for_select = Rc::clone(&site);
    let site_for_select_key = Rc::clone(&site);
    let site_for_directory = Rc::clone(&site);
    let url_for_open = site.url.clone();
    let site_for_composer = Rc::clone(&site);
    let site_for_wpcli = Rc::clone(&site);
    let site_for_edit = Rc::clone(&site);
    let site_for_export = Rc::clone(&site);

    rsx! {
        li {
            class: "animate-fade-in-up group relative transition-colors hover:bg-sunken cursor-pointer",
            role: "button",
            tabindex: 0,
            onclick: move |_ev: MouseEvent| on_select_site.call(Rc::clone(&site_for_select)),
            onkeydown: move |ev: KeyboardEvent| {
                if ev.key() == Key::Named(NamedKey::Enter) || ev.key() == Key::Character(" ".to_string()) {
                    ev.prevent_default();
                    on_select_site.call(Rc::clone(&site_for_select_key));
                }
            },
            div { class: "flex justify-between items-center px-4 py-3",
                div { class: "flex-1 min-w-0",
                    div { class: "flex items-center gap-3 mb-1",
                        div { class: "flex items-center gap-2",
                            h4 { class: "font-medium text-sm text-seasalt truncate leading-tight", "{site.name}" }
                        }
                        if is_provisioning {
                            div { class: "flex items-center gap-1.5",
                                Spinner { inline: true, svg_class: "size-3", title: "Site is being provisioned" }
                                span { class: "font-medium text-amber text-xs", "Provisioning" }
                            }
                        }
                        if !is_provisioning {
                            WpUpdatesBadge { check: updates.clone() }
                        }
                    }
                    div { class: "flex items-center gap-2 text-muted text-xs",
                        Icon { content: "\u{f024b}", class: "text-base" }
                        button {
                            "type": "button",
                            class: "min-w-0 hover:text-accent text-left truncate transition-colors cursor-pointer",
                            title: "Open folder in file manager",
                            onclick: move |ev: MouseEvent| {
                                ev.stop_propagation();
                                let _ = crate::backend::system::open_directory(&site_for_directory.path);
                            },
                            "{site.path}"
                        }
                        if !is_provisioning {
                            ActivityLabel { activity: activity.clone() }
                        }
                    }
                }
                div { class: "flex items-center gap-1",
                    button {
                        "type": "button",
                        class: "bg-transparent hover:bg-raised disabled:opacity-40 rounded-md size-9 text-muted hover:text-seasalt transition-colors cursor-pointer disabled:cursor-not-allowed",
                        title: "Open Site",
                        disabled: is_provisioning,
                        onclick: move |ev: MouseEvent| {
                            ev.stop_propagation();
                            on_open_url.call(url_for_open.clone());
                        },
                        Icon { content: "\u{f08e}", class: "text-2xl" }
                    }
                    button {
                        "type": "button",
                        class: "bg-transparent hover:bg-raised disabled:opacity-40 rounded-md size-9 text-muted hover:text-seasalt transition-colors cursor-pointer disabled:cursor-not-allowed",
                        disabled: is_provisioning,
                        title: if is_provisioning { "Site is being provisioned" } else { "Run Composer Update" },
                        onclick: move |ev: MouseEvent| {
                            ev.stop_propagation();
                            on_composer_update.call(Rc::clone(&site_for_composer));
                        },
                        Icon { content: "\u{f03d7}", class: "text-2xl" }
                    }
                    button {
                        "type": "button",
                        class: "bg-transparent hover:bg-raised disabled:opacity-40 rounded-md size-9 text-muted hover:text-seasalt transition-colors cursor-pointer disabled:cursor-not-allowed",
                        title: "Export Site",
                        disabled: is_provisioning,
                        onclick: move |ev: MouseEvent| {
                            ev.stop_propagation();
                            on_export_site.call(Rc::clone(&site_for_export));
                        },
                        Icon { content: "\u{f011d}", class: "text-2xl" }
                    }
                    button {
                        "type": "button",
                        class: "bg-transparent hover:bg-raised disabled:opacity-40 rounded-md size-9 text-muted hover:text-seasalt transition-colors cursor-pointer disabled:cursor-not-allowed",
                        title: "Run WP-CLI Command",
                        disabled: is_provisioning,
                        onclick: move |ev: MouseEvent| {
                            ev.stop_propagation();
                            on_open_wp_cli.call(Rc::clone(&site_for_wpcli));
                        },
                        Icon { content: "\u{f018d}", class: "text-xl" }
                    }
                    button {
                        "type": "button",
                        class: "bg-transparent hover:bg-raised disabled:opacity-40 rounded-md size-9 text-muted hover:text-seasalt transition-colors cursor-pointer disabled:cursor-not-allowed",
                        title: "Edit Site Settings",
                        disabled: is_provisioning,
                        onclick: move |ev: MouseEvent| {
                            ev.stop_propagation();
                            on_edit_site.call(Rc::clone(&site_for_edit));
                        },
                        Icon { content: "\u{f0493}", class: "text-xl" }
                    }
                }
            }
        }
    }
}

/// Compact "last active" marker for a site row: relative age colored by
/// staleness, plus a warning dot when git holds unsaved work.
#[component]
fn ActivityLabel(activity: Option<SiteActivity>) -> Element {
    let Some(activity) = activity else {
        return rsx! {
            span { class: "text-faint", "·" }
            Spinner { inline: true, svg_class: "size-3", title: "Checking last activity…" }
        };
    };
    let now = std::time::SystemTime::now();
    let Some(last_active) = activity.last_active() else {
        return rsx! {
            span { class: "text-faint", "·" }
            span { class: "shrink-0 text-faint whitespace-nowrap", "no files" }
        };
    };
    let staleness = activity.staleness(now);
    let color = match staleness {
        Staleness::Fresh => "text-muted",
        Staleness::Aging => "text-amber",
        Staleness::Stale => "text-crimson",
    };
    let age = format_age_short(last_active, now);
    let date = format_date(last_active);
    let unsaved = activity.unsaved_work_summary();
    let unsaved_count = activity.unsaved_work_count();

    rsx! {
        span { class: "text-faint", "·" }
        span {
            class: "flex items-center gap-1 shrink-0 whitespace-nowrap {color}",
            title: "Last activity {date}",
            if staleness != Staleness::Fresh {
                Icon { content: "\u{f0150}", class: "text-base" }
            }
            "{age}"
        }
        if let Some(summary) = unsaved {
            span {
                class: "flex items-center gap-1 shrink-0 whitespace-nowrap text-amber",
                title: "{summary}",
                Icon { content: "\u{f02a2}", class: "text-base" }
                "{unsaved_count}"
            }
        }
    }
}
