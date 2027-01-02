#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;
use alloc::vec::Vec;
use user_api::process;
use user_rt::Startup;
use user_std::service::Result;
use user_std::window::{Bounds, Desktop, DesktopEvent, Edge, WindowMode, WindowRole};

user_rt::program_entry!(run);

fn run(_startup: Startup<'_>) -> Result<()> {
    let mut desktop = Desktop::subscribe()?;
    let pid = process::id()?;
    let mut changes = Vec::new();
    desktop.manager_ready()?;
    loop {
        let DesktopEvent::Snapshot(snapshot) = desktop.next_event()? else {
            continue;
        };
        if snapshot.manager == pid && !snapshot.outputs.is_empty() {
            changes.clear();
            let select = |bounds: Bounds| {
                snapshot
                    .outputs
                    .iter()
                    .max_by_key(|output| {
                        output
                            .bounds
                            .intersection(bounds)
                            .map_or(0, |r| u64::from(r.width) * u64::from(r.height))
                    })
                    .unwrap()
            };
            for output in &snapshot.outputs {
                let mut area = output.bounds;
                for window in snapshot
                    .windows
                    .iter()
                    .filter(|w| select(w.normal_bounds).id == output.id)
                {
                    let WindowRole::Panel { edge, exclusive } = window.role else {
                        continue;
                    };
                    let mut panel = area;
                    match edge {
                        Edge::Top | Edge::Bottom => {
                            panel.height = window.normal_bounds.height.min(area.height / 2);
                            if edge == Edge::Bottom {
                                panel.y += (area.height - panel.height) as i32
                            }
                            if exclusive {
                                area.height -= panel.height;
                                if edge == Edge::Top {
                                    area.y += panel.height as i32
                                }
                            }
                        }
                        Edge::Left | Edge::Right => {
                            panel.width = window.normal_bounds.width.min(area.width / 2);
                            if edge == Edge::Right {
                                panel.x += (area.width - panel.width) as i32
                            }
                            if exclusive {
                                area.width -= panel.width;
                                if edge == Edge::Left {
                                    area.x += panel.width as i32
                                }
                            }
                        }
                    }
                    if panel != window.bounds && panel.width != 0 && panel.height != 0 {
                        changes.push((window.id, panel))
                    }
                }
                for window in snapshot
                    .windows
                    .iter()
                    .filter(|w| select(w.normal_bounds).id == output.id)
                {
                    let bounds = match window.role {
                        WindowRole::Background => output.bounds,
                        WindowRole::Application => match window.mode {
                            WindowMode::Normal => continue,
                            WindowMode::Maximized => area,
                            WindowMode::Fullscreen => output.bounds,
                        },
                        _ => continue,
                    };
                    if bounds != window.bounds {
                        changes.push((window.id, bounds))
                    }
                }
            }
            desktop.configure(&snapshot, &changes)?;
        }
    }
}
