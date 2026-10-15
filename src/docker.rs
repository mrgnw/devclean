//! Read-only Docker disk usage. Never remove files from OrbStack's mounted views.
use crossterm::event::KeyCode;
use ratatui::{prelude::*, widgets::*};
use serde_json::Value;
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

fn store_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        home.join("OrbStack/docker"),
        home.join(".orbstack/data"),
        home.join("Library/Group Containers/HUAQ24HBR6.dev.orbstack/data"),
    ];
    roots.extend(
        roots
            .clone()
            .iter()
            .filter_map(|p| fs::canonicalize(p).ok()),
    );
    roots
}

/// Cheap lexical check for directory discovery; roots are resolved once.
pub fn managed_roots() -> &'static [PathBuf] {
    static ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        env::var_os("HOME")
            .map(|h| store_roots(Path::new(&h)))
            .unwrap_or_default()
    })
}

pub fn managed_store(path: &Path) -> bool {
    managed_roots().iter().any(|root| path.starts_with(root))
}

/// Also catches aliases into a managed store before selection or deletion.
pub fn is_managed_path(path: &Path) -> bool {
    managed_store(path) || fs::canonicalize(path).is_ok_and(|p| managed_store(&p))
}

#[derive(Clone, Copy)]
pub enum Target {
    OrbStack,
    Current,
}

struct Endpoint {
    label: String,
    args: Vec<String>,
}

impl Endpoint {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("docker");
        // Pin the resolved endpoint for the entire inspection; do not let ambient
        // DOCKER_CONTEXT override an explicit --host (or vice versa).
        cmd.env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .args(&self.args)
            .args(args);
        cmd
    }
}

fn run(mut cmd: Command, cancelled: &AtomicBool) -> Result<String, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("Inspection cancelled".into());
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!("Could not run Docker: {e}. Install the Docker CLI and start your engine.")
        })?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut b = Vec::new();
        stdout.read_to_end(&mut b).map(|_| b)
    });
    let err = thread::spawn(move || {
        let mut b = Vec::new();
        stderr.read_to_end(&mut b).map(|_| b)
    });
    let started = Instant::now();
    let status = loop {
        if cancelled.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out.join();
            let _ = err.join();
            return Err("Docker inspection cancelled or timed out after 30s. Check that the engine is running; press r to retry.".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    };
    let stdout = out
        .join()
        .map_err(|_| "Docker output reader failed")?
        .map_err(|e| e.to_string())?;
    let stderr = err
        .join()
        .map_err(|_| "Docker error reader failed")?
        .map_err(|e| e.to_string())?;
    if !status.success() {
        let text = String::from_utf8_lossy(&stderr);
        return Err(format!(
            "Docker: {}. Check the engine/context and press r to retry.",
            text.trim()
        ));
    }
    String::from_utf8(stdout).map_err(|e| format!("Invalid Docker output: {e}"))
}

fn resolve(target: Target, cancelled: &AtomicBool) -> Result<Endpoint, String> {
    match target {
        Target::OrbStack => {
            let home = env::var_os("HOME")
                .ok_or("HOME is unavailable; cannot locate the local OrbStack socket")?;
            let host = format!(
                "unix://{}",
                Path::new(&home).join(".orbstack/run/docker.sock").display()
            );
            Ok(Endpoint {
                label: format!("OrbStack · {host}"),
                args: vec!["--host".into(), host],
            })
        }
        Target::Current => {
            let context = env::var("DOCKER_CONTEXT").ok().filter(|s| !s.is_empty());
            let host = env::var("DOCKER_HOST").ok().filter(|s| !s.is_empty());
            if context.is_none() {
                if let Some(host) = host {
                    return Ok(Endpoint {
                        label: format!("DOCKER_HOST · {host}"),
                        args: vec!["--host".into(), host],
                    });
                }
            }
            let context = match context {
                Some(c) => c,
                None => run(
                    {
                        let mut c = Command::new("docker");
                        c.args(["context", "show"]);
                        c
                    },
                    cancelled,
                )?
                .trim()
                .to_owned(),
            };
            if context.is_empty() {
                return Err("Docker did not report a current context".into());
            }
            let endpoint = Endpoint {
                label: context.clone(),
                args: vec!["--context".into(), context.clone()],
            };
            let text = run(
                endpoint.command(&[
                    "context",
                    "inspect",
                    &context,
                    "--format",
                    "{{json .Endpoints.docker.Host}}",
                ]),
                cancelled,
            )?;
            let host: String = serde_json::from_str(text.trim())
                .map_err(|e| format!("Could not read context endpoint: {e}"))?;
            Ok(Endpoint {
                label: format!("{context} · {host}"),
                ..endpoint
            })
        }
    }
}

#[derive(Clone, Debug)]
struct Item {
    name: String,
    size: String,
    bytes: u64,
    usage: String,
    details: String,
    candidate: bool,
}
#[derive(Clone, Default)]
struct Category {
    name: &'static str,
    summary: String,
    hint: &'static str,
    items: Vec<Item>,
}
#[derive(Clone)]
struct Report {
    endpoint: String,
    categories: Vec<Category>,
    warning: Option<String>,
}

fn field(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => "?".into(),
    }
}

// Docker's formatted sizes use SI units; retain original display precision and
// use this only for ordering. Never sum image sizes (layers can be shared).
fn size_bytes(size: &str) -> u64 {
    let size = size.trim().trim_end_matches('*');
    let split = size
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(size.len());
    let Ok(n) = size[..split].parse::<f64>() else {
        return 0;
    };
    let power = match size[split..].trim().to_ascii_lowercase().as_str() {
        "b" | "" => 0,
        "kb" | "kib" => 1,
        "mb" | "mib" => 2,
        "gb" | "gib" => 3,
        "tb" | "tib" => 4,
        "pb" | "pib" => 5,
        _ => return 0,
    };
    let base: f64 = if size.to_ascii_lowercase().contains("ib") {
        1024.0
    } else {
        1000.0
    };
    (n * base.powi(power)) as u64
}

fn project(v: &Value) -> String {
    field(v, "Labels")
        .split(',')
        .find_map(|l| {
            l.strip_prefix("com.docker.compose.project=")
                .map(str::to_owned)
        })
        .map(|p| format!(" · project {p}"))
        .unwrap_or_default()
}

fn parse_report(text: &str) -> Result<Vec<Category>, String> {
    let doc: Value = serde_json::from_str(text).map_err(|e| format!("Docker detailed disk usage is not valid JSON: {e}. Update the Docker CLI to a version supporting system df --verbose --format json."))?;
    if !doc.is_object()
        || !["Images", "Containers", "Volumes", "BuildCache"]
            .iter()
            .any(|k| doc.get(k).is_some())
    {
        return Err("Docker returned an unsupported disk-usage format; expected detailed images, containers, volumes and build cache.".into());
    }
    let specs = [
        (
            "Images",
            "Images",
            "Unused images are review candidates. Shared layers mean image sizes cannot be added; unique size is not a guaranteed saving.",
        ),
        (
            "Containers",
            "Containers",
            "Sizes cover writable layers, excluding volumes and bind mounts. Stopped containers may still contain important data.",
        ),
        (
            "Volumes",
            "Volumes",
            "Unattached volumes can still hold databases or backups. Inspect their contents and owner before removing them in Docker/OrbStack.",
        ),
        (
            "BuildCache",
            "Build cache",
            "Unused cache can be rebuilt; shared records may free no space. This covers the engine's builder, not separate buildx builders.",
        ),
    ];
    specs
        .into_iter()
        .map(|(key, name, hint)| {
            let mut cat = Category {
                name,
                hint,
                ..Default::default()
            };
            let values = match doc.get(key) {
                Some(Value::Array(a)) => a.as_slice(),
                Some(Value::Null) => &[],
                None => {
                    cat.summary = "Not reported by this Docker CLI".into();
                    &[]
                }
                _ => return Err(format!("Docker returned an invalid {key} list")),
            };
            for v in values {
                let size = field(v, "Size");
                let id = field(v, "ID");
                let (label, usage, details, candidate) = match key {
                    "Images" => {
                        let repo = field(v, "Repository");
                        let tag = field(v, "Tag");
                        let refs = field(v, "Containers");
                        let label = if repo == "<none>" {
                            format!("<untagged> {}", id.chars().take(19).collect::<String>())
                        } else {
                            format!("{repo}:{tag}")
                        };
                        (
                            label,
                            if refs == "0" {
                                "unused".into()
                            } else {
                                format!("{refs} containers")
                            },
                            format!(
                                "{id}\nUnique {} · shared {} · created {}",
                                field(v, "UniqueSize"),
                                field(v, "SharedSize"),
                                field(v, "CreatedSince")
                            ),
                            refs == "0",
                        )
                    }
                    "Containers" => {
                        let state = field(v, "State");
                        let status = field(v, "Status");
                        let stopped = state == "exited"
                            || state == "created"
                            || status.starts_with("Exited")
                            || status == "Created";
                        (
                            field(v, "Names"),
                            status,
                            format!(
                                "{id}\nImage {} · {} local volumes{}",
                                field(v, "Image"),
                                field(v, "LocalVolumes"),
                                project(v)
                            ),
                            stopped,
                        )
                    }
                    "Volumes" => {
                        let links = field(v, "Links");
                        (
                            field(v, "Name"),
                            if links == "0" {
                                "unattached — review data".into()
                            } else {
                                format!("{links} container links")
                            },
                            format!(
                                "Engine path: {}\nDriver {}{}",
                                field(v, "Mountpoint"),
                                field(v, "Driver"),
                                project(v)
                            ),
                            links == "0",
                        )
                    }
                    _ => {
                        let in_use = field(v, "InUse");
                        let shared = field(v, "Shared");
                        (
                            field(v, "Description"),
                            format!(
                                "{} · shared {shared}",
                                if in_use == "false" {
                                    "unused"
                                } else if in_use == "true" {
                                    "in use"
                                } else {
                                    "usage unknown"
                                }
                            ),
                            format!(
                                "{id} · {}\nLast used {} · {} uses",
                                field(v, "CacheType"),
                                field(v, "LastUsedSince"),
                                field(v, "UsageCount")
                            ),
                            in_use == "false",
                        )
                    }
                };
                cat.items.push(Item {
                    name: label,
                    bytes: size_bytes(&size),
                    size,
                    usage,
                    details,
                    candidate,
                });
            }
            cat.items
                .sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.name.cmp(&b.name)));
            Ok(cat)
        })
        .collect()
}

fn add_summaries(categories: &mut [Category], text: &str) -> Result<(), String> {
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("Docker summary is not valid JSON: {e}"))?;
        let kind = field(&value, "Type");
        let key = match kind.as_str() {
            "Local Volumes" => "Volumes",
            "Build Cache" => "Build cache",
            other => other,
        };
        if let Some(cat) = categories.iter_mut().find(|c| c.name == key) {
            cat.summary = format!(
                "{} total · {} active · {} used · {} reclaimable (Docker estimate)",
                field(&value, "TotalCount"),
                field(&value, "Active"),
                field(&value, "Size"),
                field(&value, "Reclaimable")
            );
        }
    }
    Ok(())
}

fn inspect(
    target: Target,
    cancelled: &AtomicBool,
    tx: &mpsc::Sender<Result<Report, String>>,
) -> Result<Report, String> {
    let endpoint = resolve(target, cancelled)?;
    let detail = run(
        endpoint.command(&["system", "df", "--verbose", "--format", "json"]),
        cancelled,
    )?;
    let mut categories = parse_report(&detail)?;
    // Show individual objects immediately; a slow summary must not hide them.
    let _ = tx.send(Ok(Report {
        endpoint: endpoint.label.clone(),
        categories: categories.clone(),
        warning: None,
    }));
    // Keep useful details even if a CLI version cannot format summary rows.
    let summary = run(
        endpoint.command(&["system", "df", "--format", "{{json .}}"]),
        cancelled,
    )
    .and_then(|text| add_summaries(&mut categories, &text));
    Ok(Report {
        endpoint: endpoint.label,
        categories,
        warning: summary.err(),
    })
}

pub struct Inspector {
    target: Target,
    rx: Option<mpsc::Receiver<Result<Report, String>>>,
    cancelled: Arc<AtomicBool>,
    report: Option<Report>,
    error: Option<String>,
    category: usize,
    cursor: usize,
}
impl Drop for Inspector {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
impl Inspector {
    pub fn new(target: Target) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(inspect(target, &worker_cancelled, &tx));
        });
        Self {
            target,
            rx: Some(rx),
            cancelled,
            report: None,
            error: None,
            category: 0,
            cursor: 0,
        }
    }
    pub fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(Ok(report)) => {
                self.report = Some(report);
            }
            Ok(Err(error)) => {
                self.error = Some(error);
                self.rx = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                if self.report.is_none() {
                    self.error = Some("Docker inspection worker stopped; press r to retry".into());
                }
                self.rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    /// Returns true when the user closes the inspector.
    pub fn key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Char('r') => {
                *self = Self::new(self.target);
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.category = (self.category + 1) % 4;
                self.cursor = 0;
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                self.category = (self.category + 3) % 4;
                self.cursor = 0;
            }
            KeyCode::Char(c @ '1'..='4') => {
                self.category = c as usize - '1' as usize;
                self.cursor = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(report) = &self.report {
                    self.cursor = (self.cursor + 1).min(
                        report.categories[self.category]
                            .items
                            .len()
                            .saturating_sub(1),
                    );
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => {
                if let Some(report) = &self.report {
                    self.cursor = report.categories[self.category]
                        .items
                        .len()
                        .saturating_sub(1);
                }
            }
            _ => {}
        }
        false
    }
    pub fn draw(&self, frame: &mut Frame) {
        let areas = Layout::vertical([
            Constraint::Length(4),
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(6),
            Constraint::Length(3),
        ])
        .split(frame.area());
        let label =
            self.report
                .as_ref()
                .map(|r| r.endpoint.as_str())
                .unwrap_or(match self.target {
                    Target::OrbStack => "OrbStack · local engine",
                    Target::Current => "Current Docker endpoint (resolving…)",
                });
        frame.render_widget(
            Paragraph::new(format!(
                " {label}\n Engine usage; mounted file/VM disk sizes are not reclaimable totals."
            ))
            .wrap(Wrap { trim: false })
            .block(
                Block::bordered()
                    .title(" Docker / OrbStack · inspect only ")
                    .title_style(Style::default().fg(Color::Cyan).bold()),
            ),
            areas[0],
        );
        let titles = ["1 Images", "2 Containers", "3 Volumes", "4 Build cache"];
        frame.render_widget(
            Tabs::new(titles)
                .select(self.category)
                .highlight_style(Style::default().fg(Color::Cyan).bold())
                .block(Block::bordered()),
            areas[1],
        );
        if let Some(report) = &self.report {
            let cat = &report.categories[self.category];
            let mut lines =
                vec![Line::from(cat.summary.clone()).style(Style::default().fg(Color::Cyan))];
            let visible = areas[2].height.saturating_sub(4) as usize;
            let offset = self.cursor.saturating_sub(visible.saturating_sub(1));
            if cat.items.is_empty() {
                lines.push(Line::from("No items reported in this category."));
            }
            for (index, item) in cat.items.iter().enumerate().skip(offset).take(visible) {
                let width = areas[2].width.saturating_sub(38).max(10) as usize;
                let name: String = item.name.chars().take(width).collect();
                let line = Line::from(vec![
                    Span::styled(
                        if item.candidate { " ◇ " } else { " · " },
                        Style::default().fg(if item.candidate {
                            Color::Yellow
                        } else {
                            Color::DarkGray
                        }),
                    ),
                    Span::raw(format!("{:>9}  {:width$}  {}", item.size, name, item.usage)),
                ]);
                lines.push(if index == self.cursor {
                    line.style(Style::default().bg(Color::DarkGray))
                } else {
                    line
                });
            }
            frame.render_widget(
                Paragraph::new(lines).block(Block::bordered().title(format!(
                    " {} items · largest first · ◇ review candidate ",
                    cat.items.len()
                ))),
                areas[2],
            );
            let detail = cat
                .items
                .get(self.cursor)
                .map(|i| {
                    format!(
                        "{} · {} · {}\n{}\n{}",
                        i.name, i.size, i.usage, i.details, cat.hint
                    )
                })
                .unwrap_or_else(|| cat.hint.into());
            let detail = if let Some(w) = &report.warning {
                format!("{detail}\nSummary unavailable: {w}")
            } else {
                detail
            };
            frame.render_widget(
                Paragraph::new(detail)
                    .wrap(Wrap { trim: false })
                    .block(Block::bordered()),
                areas[3],
            );
        } else {
            let message = self
                .error
                .as_deref()
                .unwrap_or("Reading Docker disk usage… You can return with Esc while this runs.");
            frame.render_widget(
                Paragraph::new(message)
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(if self.error.is_some() {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    }))
                    .block(Block::bordered()),
                areas[2],
            );
        }
        frame.render_widget(Paragraph::new(" ↑↓ move | 1–4 / Tab category | r refresh | Esc back · Manage reviewed items in Docker/OrbStack").wrap(Wrap {trim:false}).block(Block::bordered()),areas[4]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detailed_report_keeps_usage_and_sorts_sizes_without_summing_shared_layers() {
        let report = parse_report(r#"{"Images":[{"Repository":"small","Tag":"latest","Size":"900MB","UniqueSize":"50MB","SharedSize":"850MB","Containers":"0"},{"Repository":"large","Tag":"v1","Size":"2GB","UniqueSize":"1GB","SharedSize":"1GB","Containers":"2"}],"Containers":[{"Names":"database","Size":"2kB","State":"running","Status":"Up 2 days","Image":"postgres:18","LocalVolumes":"1"}],"Volumes":[{"Name":"database_data","Size":"12GB","Links":"0","Mountpoint":"/var/lib/docker/volumes/database_data/_data","Labels":"com.docker.compose.project=example","Driver":"local"}],"BuildCache":[{"Description":"COPY source","Size":"3MB","InUse":"false","Shared":"true","LastUsedSince":"2 days ago","UsageCount":"2"}]}"#).unwrap();
        assert_eq!(report[0].items[0].name, "large:v1");
        assert!(!report[0].items[0].candidate);
        assert!(report[0].items[1].candidate);
        assert!(
            report[0].items[0]
                .details
                .contains("Unique 1GB · shared 1GB")
        );
        assert!(!report[1].items[0].candidate);
        assert!(report[2].items[0].usage.contains("review data"));
        assert!(report[2].items[0].details.contains("project example"));
        assert!(report[3].items[0].usage.contains("shared true"));
    }
    #[test]
    fn empty_missing_and_malformed_data_are_distinct() {
        let categories =
            parse_report(r#"{"Images":null,"Containers":[],"Volumes":[],"BuildCache":[]}"#)
                .unwrap();
        assert!(categories.iter().all(|c| c.items.is_empty()));
        assert!(parse_report("{}").is_err());
        assert!(parse_report("TYPE SIZE\nImages 2GB").is_err());
        assert!(parse_report(r#"{"Images":{}}"#).is_err());
        let missing = parse_report(r#"{"Images":[]}"#).unwrap();
        assert!(missing[3].summary.contains("Not reported"));
    }
    #[test]
    fn unknown_usage_is_never_called_unused() {
        let report =
            parse_report(r#"{"Images":[{"Size":"N/A"}],"Volumes":[{}],"BuildCache":[{}]}"#)
                .unwrap();
        assert!(!report[0].items[0].candidate);
        assert!(!report[2].items[0].candidate);
        assert!(!report[3].items[0].candidate);
        assert_eq!(size_bytes("1.5GB"), 1_500_000_000);
        assert_eq!(size_bytes("1 GiB"), 1_073_741_824);
        assert_eq!(size_bytes("N/A"), 0);
    }
    #[test]
    fn summary_uses_daemon_estimates_not_item_sums() {
        let mut categories = parse_report(r#"{"Images":[],"Volumes":[]}"#).unwrap();
        add_summaries(&mut categories,"{\"Type\":\"Images\",\"TotalCount\":\"2\",\"Active\":\"1\",\"Size\":\"1GB\",\"Reclaimable\":\"100MB (10%)\"}\n{\"Type\":\"Local Volumes\",\"TotalCount\":\"1\",\"Active\":\"0\",\"Size\":\"2GB\",\"Reclaimable\":\"2GB (100%)\"}").unwrap();
        assert!(categories[0].summary.contains("1GB used"));
        assert!(categories[2].summary.contains("Docker estimate"));
    }
    #[test]
    fn store_boundaries_do_not_capture_project_docker_folders() {
        let roots = store_roots(Path::new("/test/home"));
        let managed = |p: &str| roots.iter().any(|root| Path::new(p).starts_with(root));
        assert!(managed("/test/home/OrbStack/docker/volumes/database"));
        assert!(!managed("/test/home/dev/project/docker"));
        assert!(!managed("/test/home/OrbStack/docker-backup"));
    }
    #[test]
    fn endpoint_commands_pin_target_and_only_inspect() {
        let endpoint = Endpoint {
            label: "test".into(),
            args: vec!["--host".into(), "unix:///test.sock".into()],
        };
        let cmd = endpoint.command(&["system", "df", "--verbose", "--format", "json"]);
        assert_eq!(
            cmd.get_args()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "--host",
                "unix:///test.sock",
                "system",
                "df",
                "--verbose",
                "--format",
                "json"
            ]
        );
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "DOCKER_CONTEXT" && v.is_none())
        );
    }
    fn test_inspector(report: Option<Report>, error: Option<String>) -> Inspector {
        Inspector {
            target: Target::OrbStack,
            rx: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            report,
            error,
            category: 0,
            cursor: 0,
        }
    }

    fn rendered(inspector: &Inspector, width: u16, height: u16) -> String {
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| inspector.draw(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn inspector_renders_loading_error_and_small_terminals() {
        let loading = test_inspector(None, None);
        assert!(rendered(&loading, 100, 30).contains("Reading Docker disk usage"));
        let error = test_inspector(
            None,
            Some("Docker engine unavailable; press r to retry".into()),
        );
        assert!(rendered(&error, 100, 30).contains("engine unavailable"));
        for (width, height) in [(20, 5), (60, 16), (80, 24)] {
            rendered(&loading, width, height);
            rendered(&error, width, height);
        }
    }

    #[test]
    fn inspector_navigation_and_detail_are_read_only() {
        let categories = parse_report(r#"{"Images":[{"Repository":"example","Tag":"v1","Size":"2GB","Containers":"0","SharedSize":"1GB","UniqueSize":"1GB"}],"Volumes":[]}"#).unwrap();
        let mut inspector = test_inspector(
            Some(Report {
                endpoint: "OrbStack local".into(),
                categories,
                warning: None,
            }),
            None,
        );
        let screen = rendered(&inspector, 100, 30);
        assert!(screen.contains("example:v1"));
        assert!(screen.contains("Unique 1GB"));
        assert!(screen.contains("inspect only"));
        assert!(!inspector.key(KeyCode::Char('3')));
        assert_eq!(inspector.category, 2);
        assert!(rendered(&inspector, 100, 30).contains("No items reported"));
        assert!(!inspector.key(KeyCode::Char(' ')));
        assert!(!inspector.key(KeyCode::Enter));
        assert!(inspector.key(KeyCode::Esc));
        rendered(&inspector, 20, 5);
    }
}
