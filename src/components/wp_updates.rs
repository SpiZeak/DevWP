//! Available WordPress updates (core, plugins, translations): background
//! checks via WP-CLI and their renderings. Display only — nothing here
//! installs an update.

use crate::backend::docker::{Container, ContainerState};
use crate::backend::site::{Site, SiteStatus};
use crate::backend::utils::DB_HOST;
use crate::backend::wp_cli::{
    check_wp_updates, WpUpdateCheck, WpUpdateProgress, WpUpdates, WEB_CONTAINER_NAME,
    WP_UPDATE_STEPS,
};
use crate::components::ui::{Icon, Spinner};
use crate::state;
use dioxus::prelude::*;
use futures_util::stream::{self, StreamExt};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Sites checked at once: each check boots WordPress several times and
/// calls api.wordpress.org.
const PARALLEL_CHECKS: usize = 3;

/// Whether the web and database containers are up (and not still starting),
/// so WP-CLI can boot WordPress.
pub fn stack_ready(containers: &[Container]) -> bool {
    [WEB_CONTAINER_NAME, DB_HOST].iter().all(|name| {
        containers.iter().any(|c| {
            c.name == *name
                && c.state == ContainerState::Running
                && !matches!(c.health.as_deref(), Some("starting" | "unhealthy"))
        })
    })
}

/// `(finished, total)` over all known checks while any is queued or running;
/// `None` when nothing is in flight.
pub fn check_run_progress(checks: &HashMap<String, WpUpdateCheck>) -> Option<(usize, usize)> {
    let in_flight = checks
        .values()
        .filter(|c| matches!(c, WpUpdateCheck::Queued | WpUpdateCheck::Checking(_)))
        .count();
    (in_flight > 0).then(|| (checks.len() - in_flight, checks.len()))
}

/// Check every site that has no result yet (or whose last check failed) in
/// the background, publishing progress and each result to
/// `state::wp_updates` as it lands. Call only while [`stack_ready`].
pub fn start_wp_update_checks(sites: Vec<Site>) {
    let names: Vec<String> = sites.iter().map(|s| s.name.clone()).collect();
    state::retain_wp_updates(&names);

    let pending: Vec<Site> = {
        // `peek`: the caller's effect must not re-run on every result.
        let checks = state::wp_updates_signal().peek();
        sites
            .into_iter()
            .filter(|s| {
                s.status != SiteStatus::Provisioning
                    && matches!(checks.get(&s.name), None | Some(WpUpdateCheck::Failed(_)))
            })
            .collect()
    };
    if pending.is_empty() {
        return;
    }
    for site in &pending {
        state::set_wp_update_check(site.name.clone(), WpUpdateCheck::Queued);
    }

    spawn(async move {
        stream::iter(pending)
            .map(|site| async move {
                let name = site.name.clone();
                let progress_name = name.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let started = Instant::now();
                    check_wp_updates(&site, |step, partial| {
                        state::update_wp_update_check(
                            &progress_name,
                            WpUpdateCheck::Checking(WpUpdateProgress {
                                step,
                                started,
                                partial: partial.clone(),
                            }),
                        );
                    })
                })
                .await;
                (name, result)
            })
            .buffer_unordered(PARALLEL_CHECKS)
            .for_each(|(name, result)| async move {
                let check = match result {
                    Ok(Ok(updates)) => WpUpdateCheck::Done(updates),
                    Ok(Err(e)) => WpUpdateCheck::Failed(e),
                    Err(e) => WpUpdateCheck::Failed(format!("task error: {e}")),
                };
                state::update_wp_update_check(&name, check);
            })
            .await;
    });
}

/// "Checking plugin updates (3/5)".
fn step_label(step: usize) -> String {
    let what = WP_UPDATE_STEPS.get(step).copied().unwrap_or("updates");
    format!("Checking {what} ({}/{})", step + 1, WP_UPDATE_STEPS.len())
}

/// Compact marker for a site row: update count, a step ring while checking,
/// an hourglass while queued, or a faint warning when the check failed.
/// Nothing when up to date. Always the same slot size, so the row does not
/// shift as the state changes.
#[component]
pub fn WpUpdatesBadge(check: Option<WpUpdateCheck>) -> Element {
    let marker = match check {
        Some(WpUpdateCheck::Queued) => rsx! {
            span { class: "text-faint", title: "WordPress update check queued",
                Icon { content: "\u{f051f}", class: "text-sm" }
            }
        },
        Some(WpUpdateCheck::Checking(progress)) => {
            let label = step_label(progress.step);
            rsx! {
                span { class: "flex", title: "{label}…",
                    StepRing { step: progress.step }
                }
            }
        }
        Some(WpUpdateCheck::Failed(error)) => rsx! {
            span { class: "text-faint", title: "WordPress update check failed: {error}",
                Icon { content: "\u{f0026}", class: "text-sm" }
            }
        },
        Some(WpUpdateCheck::Done(updates)) if updates.total() > 0 => {
            let summary = updates.summary();
            let total = updates.total();
            rsx! {
                span {
                    class: "flex items-center gap-1 bg-accent/15 px-2 py-0.5 rounded-full font-medium text-accent text-xs",
                    title: "Updates available: {summary}",
                    Icon { content: "\u{f06b0}", class: "text-sm" }
                    "{total}"
                }
            }
        }
        _ => rsx! {},
    };

    rsx! {
        span { class: "inline-flex items-center h-5 min-w-12 shrink-0", {marker} }
    }
}

/// Ring of one segment per check step: finished steps solid, the running
/// one pulsing, the rest dim.
#[component]
fn StepRing(step: usize) -> Element {
    let steps = WP_UPDATE_STEPS.len();
    let circumference = 2.0 * std::f64::consts::PI * 6.0;
    let segment = circumference / steps as f64;
    let dash = format!("{:.2} {circumference:.2}", segment - 1.6);

    rsx! {
        svg { class: "size-3.5 -rotate-90", view_box: "0 0 16 16", fill: "none",
            for i in 0..steps {
                circle {
                    key: "{i}",
                    cx: "8",
                    cy: "8",
                    r: "6",
                    stroke: "currentColor",
                    stroke_width: "2.5",
                    stroke_dasharray: "{dash}",
                    stroke_dashoffset: format!("{:.2}", -(i as f64) * segment),
                    class: if i < step {
                        "text-accent"
                    } else if i == step {
                        "text-accent/60 animate-pulse"
                    } else {
                        "text-border"
                    },
                }
            }
        }
    }
}

/// Seconds since `started`, re-rendered every second while mounted.
#[component]
fn ElapsedSeconds(started: Instant) -> Element {
    let mut tick = use_signal(|| 0u64);
    use_future(move || async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            *tick.write() += 1;
        }
    });
    let _ = tick();
    let seconds = started.elapsed().as_secs();
    rsx! { "{seconds} s" }
}

/// "WordPress updates" section of the site detail.
#[component]
pub fn WpUpdatesSection(check: Option<WpUpdateCheck>) -> Element {
    let body = match check {
        None => rsx! {
            p { class: "bg-sunken px-3 py-2 rounded-md text-muted text-sm",
                "Checked automatically once the web and database containers are running."
            }
        },
        Some(WpUpdateCheck::Queued) => update_table(
            &WpUpdates::default(),
            Some(rsx! {
                Icon { content: "\u{f051f}", class: "text-sm" }
                span { "Queued — waiting for other sites to finish checking" }
            }),
        ),
        Some(WpUpdateCheck::Checking(progress)) => {
            let label = step_label(progress.step);
            update_table(
                &progress.partial,
                Some(rsx! {
                    Spinner { svg_class: "size-3" }
                    span { "{label}…" }
                    span { class: "text-faint", "·" }
                    span { class: "font-mono text-faint",
                        ElapsedSeconds { started: progress.started }
                    }
                }),
            )
        }
        Some(WpUpdateCheck::Failed(error)) => rsx! {
            p { class: "bg-crimson/10 px-3 py-2 border border-crimson/30 rounded-md text-crimson text-sm",
                "{error}"
            }
        },
        Some(WpUpdateCheck::Done(updates)) if updates.total() == 0 => rsx! {
            p { class: "bg-sunken px-3 py-2 rounded-md text-emerald text-sm",
                "WordPress {updates.version} — everything is up to date"
            }
        },
        Some(WpUpdateCheck::Done(updates)) => update_table(&updates, None),
    };

    rsx! {
        div {
            div { class: "flex items-center gap-2 text-muted text-xs mb-1.5",
                Icon { content: "\u{f06b0}", class: "text-base" }
                span { "WordPress updates" }
            }
            {body}
        }
    }
}

/// Table of `updates`. With `pending` (the status of a queued or running
/// check), rows found so far are followed by that status and placeholder
/// rows for what is still to come.
fn update_table(updates: &WpUpdates, pending: Option<Element>) -> Element {
    let head = "px-3 py-1.5 font-medium text-faint text-xs text-left uppercase tracking-wide";
    let cell = "px-3 py-1.5";
    let version = "px-3 py-1.5 font-mono whitespace-nowrap";
    let placeholder = "block bg-raised rounded h-2.5 animate-pulse";

    rsx! {
        div { class: "bg-sunken border border-border rounded-md overflow-hidden",
            table { class: "w-full text-sm",
                thead { class: "border-b border-border",
                    tr {
                        th { class: head, "Type" }
                        th { class: head, "Name" }
                        th { class: head, "Installed" }
                        th { class: head, "Available" }
                    }
                }
                tbody { class: "divide-y divide-border",
                    for new_version in updates.core.iter() {
                        tr { key: "core-{new_version}",
                            td { class: "{cell} text-muted", "Core" }
                            td { class: "{cell} text-seasalt", "WordPress" }
                            td { class: "{version} text-muted", "{updates.version}" }
                            td { class: "{version} text-accent", "{new_version}" }
                        }
                    }
                    for plugin in updates.plugins.iter() {
                        tr { key: "plugin-{plugin.name}",
                            td { class: "{cell} text-muted", "Plugin" }
                            td { class: "{cell} text-seasalt break-words", "{plugin.name}" }
                            td { class: "{version} text-muted", "{plugin.version}" }
                            td { class: "{version} text-accent", "{plugin.update}" }
                        }
                    }
                    for translation in updates.translations.iter() {
                        tr { key: "lang-{translation.plugin:?}-{translation.language}",
                            td { class: "{cell} text-muted", "Translation" }
                            td { class: "{cell} text-seasalt break-words",
                                {translation.plugin.clone().unwrap_or_else(|| "WordPress".to_string())}
                            }
                            td { class: "{version} text-faint", "—" }
                            td { class: "{version} text-accent", "{translation.language}" }
                        }
                    }
                    if let Some(status) = pending {
                        tr {
                            td { class: "{cell} text-muted", colspan: "4",
                                div { class: "flex items-center gap-2", {status} }
                            }
                        }
                        for i in 0..2 {
                            tr { key: "pending-{i}",
                                td { class: cell, span { class: "{placeholder} w-14" } }
                                td { class: cell, span { class: "{placeholder} w-32" } }
                                td { class: cell, span { class: "{placeholder} w-10" } }
                                td { class: cell, span { class: "{placeholder} w-10" } }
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
    use super::*;

    fn container(name: &str, state: ContainerState, health: Option<&str>) -> Container {
        Container {
            id: name.to_string(),
            name: name.to_string(),
            state,
            health: health.map(String::from),
            version: None,
        }
    }

    #[test]
    fn stack_ready_needs_running_web_and_db() {
        let web = container(WEB_CONTAINER_NAME, ContainerState::Running, None);
        let db = container(DB_HOST, ContainerState::Running, Some("healthy"));
        assert!(stack_ready(&[web.clone(), db.clone()]));
        assert!(!stack_ready(std::slice::from_ref(&web)));
        assert!(!stack_ready(&[
            web.clone(),
            container(DB_HOST, ContainerState::Running, Some("starting")),
        ]));
        assert!(!stack_ready(&[
            container(WEB_CONTAINER_NAME, ContainerState::Exited, None),
            db,
        ]));
    }

    #[test]
    fn check_run_progress_counts_only_while_in_flight() {
        let mut checks: HashMap<String, WpUpdateCheck> = HashMap::new();
        assert_eq!(check_run_progress(&checks), None);
        checks.insert("a".into(), WpUpdateCheck::Done(WpUpdates::default()));
        checks.insert("b".into(), WpUpdateCheck::Failed("x".into()));
        assert_eq!(check_run_progress(&checks), None);
        checks.insert("c".into(), WpUpdateCheck::Queued);
        checks.insert(
            "d".into(),
            WpUpdateCheck::Checking(WpUpdateProgress {
                step: 2,
                started: Instant::now(),
                partial: WpUpdates::default(),
            }),
        );
        assert_eq!(check_run_progress(&checks), Some((2, 4)));
    }

    #[test]
    fn step_label_counts_from_one() {
        assert_eq!(step_label(0), "Checking WordPress version (1/5)");
        assert_eq!(step_label(4), "Checking plugin translations (5/5)");
    }
}
