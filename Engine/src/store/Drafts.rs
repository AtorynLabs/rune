//! One locked snapshot for unsent project compositions. Windows in the same
//! canonical project share one live workspace draft (`ProjectDrafts::shared`
//! and `ProjectDrafts::revision`), while each frontend keeps its own token for
//! metadata/history and promotion idempotency.

use super::composer::Composer;
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub token: String,
    pub order: u64,
    pub composer: Composer,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSignal {
    pub generation: u64,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectDrafts {
    pub project: String,
    pub generation: u64,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<Composer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_session: Option<i64>,
    #[serde(default)]
    pub updated_at: i64,
    pub entries: Vec<Entry>,
    /// The order at which a composition was last emptied: a new window that
    /// restores the newest composition restores none when nothing was written
    /// after it.
    ///
    /// # Why not an empty entry
    ///
    /// It was one — the emptied composition kept as a tombstone, so an older,
    /// non-empty one was not resurrected in its place. Every window closed
    /// without a word left one behind, and `drafts.json` filled with entries
    /// holding nothing (owner, 2026-10-09: an entry with no data is not kept).
    /// One number says what the tombstones said.
    #[serde(default)]
    pub cleared: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Registry {
    pub clock: u64,
    pub projects: BTreeMap<String, ProjectDrafts>,
}

impl Registry {
    /// Hold the rule that no entry holds nothing, whoever wrote the file last.
    ///
    /// The format-5 upgrade takes them out once, but a window of the previous
    /// build that is open on a draft holds no session, so the upgrade does not
    /// wait for it: it still writes its emptied composition as an entry on its
    /// way to `exec` the new build (measured: the tombstone was back 0.6 s
    /// after the upgrade). Every write here folds such an entry into the
    /// project's `cleared`, exactly as the upgrade does.
    fn drop_empty(&mut self) {
        for stored in self.projects.values_mut() {
            if stored.shared.as_ref().is_some_and(Composer::holds_nothing) {
                self.clock = self.clock.saturating_add(1);
                stored.cleared = stored.cleared.max(self.clock);
                stored.shared = None;
            }
            let newest = stored
                .entries
                .iter()
                .filter(|entry| entry.composer.holds_nothing())
                .map(|entry| entry.order)
                .max();
            if let Some(order) = newest {
                stored.cleared = stored.cleared.max(order);
                stored
                    .entries
                    .retain(|entry| !entry.composer.holds_nothing());
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Draft {
    pub token: String,
    pub project: String,
    pub generation: u64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_session: Option<i64>,
    pub composer: Composer,
    pub history: Vec<Entry>,
}

impl Draft {
    pub fn validate(&self) -> Result<()> {
        if self.token.is_empty()
            || self.token.len() > 256
            || !self
                .token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(Error::invalid("Draft identity is invalid."));
        }
        let canonical = crate::platform::canonical(Path::new(&self.project))?;
        if !canonical.is_dir() || canonical.to_string_lossy() != self.project {
            return Err(Error::invalid(
                "Draft workspace must be a canonical project directory.",
            ));
        }
        self.composer.validate()
    }
}

pub struct Drafts {
    root: PathBuf,
}

impl Drafts {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// All read/modify/write operations share this lock and atomic writer. Lock
    /// inode lives outside the renamed snapshot and must never be deleted.
    pub fn locked<T>(&self, operation: impl FnOnce(&mut Registry) -> Result<T>) -> Result<T> {
        let _lock =
            crate::lock::exclusive(&self.root.join("run/Drafts.lock"), crate::lock::Wait::Yes)?;
        let path = self.root.join("drafts.json");
        let (existed, mut registry) = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(registry) => (true, registry),
                // A registry something else damaged never stops a window from
                // opening (owner, 2026-10-16): it is kept aside — it may hold
                // words not yet sent — and a fresh one is started.
                Err(_) => {
                    let aside = self
                        .root
                        .join("backups")
                        .join(format!("Drafts-{}.json", super::now_ms()));
                    std::fs::create_dir_all(aside.parent().expect("backups folder"))?;
                    std::fs::rename(&path, &aside)?;
                    (false, Registry::default())
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (false, Registry::default())
            }
            Err(error) => return Err(error.into()),
        };
        let before = serde_json::to_vec(&registry)?;
        registry.drop_empty();
        let result = operation(&mut registry)?;
        let after = serde_json::to_vec(&registry)?;
        if (!existed && !registry.projects.is_empty()) || (existed && before != after) {
            std::fs::create_dir_all(path.parent().unwrap())?;
            crate::settings::secrets::atomic_write(&path, &super::jsonl::pretty(&registry)?)?;
        }
        Ok(result)
    }

    /// Drop every unsent composition kept for `project`, a path recorded when
    /// it existed: the project is gone, and so is anything it would restore.
    pub fn forget(&self, project: &Path) -> Result<()> {
        let key = crate::project::project_key(project);
        self.locked(|registry| {
            registry.projects.remove(&key);
            Ok(())
        })?;
        // The generation mirror goes with the drafts it counts.
        let _ = std::fs::remove_file(self.root.join("run").join(format!("{key}.gen")));
        Ok(())
    }

    pub(crate) fn signal_path(root: &Path, key: &str) -> PathBuf {
        root.join("run").join(format!("{key}.gen"))
    }

    pub(crate) fn write_signal(root: &Path, key: &str, signal: DraftSignal) {
        let path = Self::signal_path(root, key);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&signal) {
            let _ = crate::settings::secrets::atomic_write(&path, &bytes);
        }
    }

    /// Lightweight poll for `DraftCheck`: reads `run/{key}.gen` directly when valid
    /// JSON or legacy 8-byte generation file, falling back to the registry lock once.
    pub fn read_signal(&self, project: &Path) -> Result<DraftSignal> {
        let canonical =
            crate::platform::canonical(project).unwrap_or_else(|_| project.to_path_buf());
        let key = crate::project::project_key(&canonical);
        let gen_file = Self::signal_path(&self.root, &key);
        if let Ok(bytes) = std::fs::read(&gen_file) {
            if let Ok(signal) = serde_json::from_slice::<DraftSignal>(&bytes) {
                return Ok(signal);
            }
            if bytes.len() == 8 {
                let generation = u64::from_le_bytes(bytes.try_into().unwrap());
                return Ok(DraftSignal {
                    generation,
                    revision: 0,
                    session: None,
                });
            }
        }
        self.locked(|registry| {
            let signal = registry
                .projects
                .get(&key)
                .map(|stored| DraftSignal {
                    generation: stored.generation,
                    revision: stored.revision,
                    session: stored.promoted_session,
                })
                .unwrap_or_default();
            Self::write_signal(&self.root, &key, signal);
            Ok(signal)
        })
    }

    /// Visiting a project assigns a frontend token (or reuses the caller's),
    /// returning the shared workspace composer state for that project.
    pub fn open(&self, project: &Path, defaults: Composer, token: Option<String>) -> Result<Draft> {
        let project = crate::platform::canonical(project)?
            .to_string_lossy()
            .into_owned();
        let key = crate::capabilities::config::project_key(Path::new(&project));
        let token = token.unwrap_or_else(|| {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            format!(
                "{}-{}-{}-{}",
                std::process::id(),
                super::now_ms(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                crate::tools::unique_persist_id(&self.root.join("run"), ".draft")
            )
        });
        self.locked(|registry| {
            let mut composer = defaults;
            let mut generation = 0;
            let mut updated_at = 0;
            let mut promoted_session = None;
            let mut history = Vec::new();
            if let Some(stored) = registry.projects.get_mut(&key) {
                if stored.project != project {
                    return Err(Error::invalid(
                        "Draft project identity does not match its canonical path.",
                    ));
                }
                generation = stored.generation;
                updated_at = stored.updated_at;
                promoted_session = stored.promoted_session;
                let mut signal_dirty = false;
                if let Some(ref mut shared) = stored.shared {
                    if shared.restore(Path::new(&project)) {
                        stored.revision = stored.revision.saturating_add(1);
                        shared.revision = stored.revision;
                        signal_dirty = true;
                    }
                }
                for entry in &mut stored.entries {
                    if entry.composer.restore(Path::new(&project)) {
                        entry.composer.revision = entry.composer.revision.saturating_add(1);
                    }
                }
                history = stored.entries.clone();
                history.sort_by_key(|entry| entry.order);
                // A composition emptied after the newest one is not permission
                // to resurrect an older entry from a pre-shared drafts file.
                let cleared = stored.cleared;
                if let Some(ref shared) = stored.shared {
                    composer = shared.clone();
                    composer.revision = stored.revision;
                } else if let Some(last) = history.last().filter(|entry| entry.order > cleared) {
                    composer = last.composer.clone();
                    composer.revision = stored.revision;
                } else {
                    composer.revision = stored.revision;
                    if cleared > 0 && stored.revision > 0 {
                        composer.cleared = true;
                    }
                }
                if signal_dirty {
                    Self::write_signal(
                        &self.root,
                        &key,
                        DraftSignal {
                            generation,
                            revision: stored.revision,
                            session: promoted_session,
                        },
                    );
                }
            }
            Ok(Draft {
                token,
                project,
                generation,
                updated_at,
                promoted_session,
                composer,
                history,
            })
        })
    }

    /// Save changes to the shared project draft. A stale generation returns the
    /// consumed draft without inserting old text into the next generation; a
    /// concurrent peer edit (`base != revision`) returns the latest authoritative
    /// shared draft without error so the caller can rebase cleanly.
    pub fn save(&self, draft: &Draft, base: u64, mut composer: Composer) -> Result<Draft> {
        draft.validate()?;
        composer.validate()?;
        let key = crate::capabilities::config::project_key(Path::new(&draft.project));
        self.locked(|registry| {
            let (stored_generation, promoted_session, updated_at) =
                registry.projects.get(&key).map_or((0, None, 0), |stored| {
                    (
                        stored.generation,
                        stored.promoted_session,
                        stored.updated_at,
                    )
                });
            if stored_generation != draft.generation {
                return Ok(Draft {
                    generation: stored_generation,
                    promoted_session,
                    updated_at,
                    composer: Composer {
                        settings: composer.settings,
                        mode: composer.mode,
                        ..Default::default()
                    },
                    history: Vec::new(),
                    ..draft.clone()
                });
            }
            if composer.holds_nothing() {
                return clear_shared(&self.root, registry, &key, draft, base, composer);
            }
            let stored = registry
                .projects
                .entry(key.clone())
                .or_insert_with(|| ProjectDrafts {
                    project: draft.project.clone(),
                    ..Default::default()
                });
            if stored.project != draft.project {
                return Err(Error::invalid("Draft project identity mismatch."));
            }
            if stored.revision != base {
                let current_composer = authoritative_composer(stored, &composer);
                return Ok(Draft {
                    composer: current_composer,
                    updated_at: stored.updated_at,
                    promoted_session: stored.promoted_session,
                    history: stored.entries.clone(),
                    ..draft.clone()
                });
            }
            composer.restore(Path::new(&draft.project));
            composer.cleared = false;
            stored.revision = stored
                .revision
                .checked_add(1)
                .ok_or_else(|| Error::Internal("Draft revision exhausted".into()))?;
            composer.revision = stored.revision;
            registry.clock = registry
                .clock
                .checked_add(1)
                .ok_or_else(|| Error::Internal("Draft order exhausted".into()))?;
            stored.updated_at = super::sessions::monotonic_stamp();
            stored.shared = Some(composer.clone());
            let entry = Entry {
                token: draft.token.clone(),
                order: registry.clock,
                composer: composer.clone(),
            };
            if let Some(index) = stored
                .entries
                .iter()
                .position(|entry| entry.token == draft.token)
            {
                stored.entries[index] = entry;
            } else {
                stored.entries.push(entry);
            }
            Self::write_signal(
                &self.root,
                &key,
                DraftSignal {
                    generation: stored.generation,
                    revision: stored.revision,
                    session: stored.promoted_session,
                },
            );
            Ok(Draft {
                composer,
                updated_at: stored.updated_at,
                promoted_session: stored.promoted_session,
                history: stored.entries.clone(),
                ..draft.clone()
            })
        })
    }
}

fn authoritative_composer(stored: &ProjectDrafts, fallback: &Composer) -> Composer {
    if let Some(ref shared) = stored.shared {
        let mut c = shared.clone();
        c.revision = stored.revision;
        return c;
    }
    if let Some(last) = stored
        .entries
        .iter()
        .filter(|entry| entry.order > stored.cleared)
        .max_by_key(|entry| entry.order)
    {
        let mut c = last.composer.clone();
        c.revision = stored.revision;
        return c;
    }
    Composer {
        revision: stored.revision,
        settings: fallback.settings.clone(),
        mode: fallback.mode.clone(),
        cleared: stored.cleared > 0,
        ..Default::default()
    }
}

/// Clear the shared workspace draft: forgets active shared composition and bumps
/// project revision + `cleared` so peers see the clear in real time.
///
/// Nothing is written for a project that never kept anything and is not
/// clearing anything — a visit is not a composition.
fn clear_shared(
    root: &Path,
    registry: &mut Registry,
    key: &str,
    draft: &Draft,
    base: u64,
    mut composer: Composer,
) -> Result<Draft> {
    let Some(stored) = registry.projects.get_mut(key) else {
        composer.revision = 0;
        return Ok(Draft {
            composer,
            updated_at: 0,
            promoted_session: None,
            history: Vec::new(),
            ..draft.clone()
        });
    };
    if stored.project != draft.project {
        return Err(Error::invalid("Draft project identity mismatch."));
    }
    if stored.revision != base {
        let current_composer = authoritative_composer(stored, &composer);
        return Ok(Draft {
            composer: current_composer,
            updated_at: stored.updated_at,
            promoted_session: stored.promoted_session,
            history: stored.entries.clone(),
            ..draft.clone()
        });
    }
    if stored.shared.is_some() || !stored.entries.is_empty() || composer.cleared {
        registry.clock = registry
            .clock
            .checked_add(1)
            .ok_or_else(|| Error::Internal("Draft order exhausted".into()))?;
        stored.revision = stored
            .revision
            .checked_add(1)
            .ok_or_else(|| Error::Internal("Draft revision exhausted".into()))?;
        stored.cleared = registry.clock;
        stored.updated_at = super::sessions::monotonic_stamp();
        stored.shared = None;
        stored.entries.clear();
        composer.cleared = true;
        Drafts::write_signal(
            root,
            key,
            DraftSignal {
                generation: stored.generation,
                revision: stored.revision,
                session: stored.promoted_session,
            },
        );
    }
    composer.revision = stored.revision;
    Ok(Draft {
        composer,
        updated_at: stored.updated_at,
        promoted_session: stored.promoted_session,
        history: Vec::new(),
        ..draft.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_tokens_validate_and_invalid_tokens_cannot_write() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        let mut draft = drafts
            .open(
                &std::env::temp_dir(),
                Composer::default(),
                Some("frontend_token-1".into()),
            )
            .unwrap();
        assert!(draft.validate().is_ok());
        draft.token = "../other".into();
        assert!(drafts
            .save(
                &draft,
                0,
                Composer {
                    text: "invalid".into(),
                    ..Default::default()
                }
            )
            .is_err());
    }

    #[test]
    fn visits_are_lazy_edits_coalesce_and_clear_does_not_resurrect_history() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        let project = std::env::temp_dir();
        let mut first = drafts.open(&project, Composer::default(), None).unwrap();
        assert!(!db.jsonl.root().join("sessions").exists());
        first = drafts
            .save(
                &first,
                0,
                Composer {
                    text: "a".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        first = drafts
            .save(
                &first,
                1,
                Composer {
                    text: "aa".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(first.history.len(), 1);
        let restored = drafts.open(&project, Composer::default(), None).unwrap();
        assert_eq!(restored.composer.text, "aa");
        let cleared = drafts
            .save(
                &restored,
                restored.composer.revision,
                Composer {
                    cleared: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(drafts
            .open(&project, Composer::default(), None)
            .unwrap()
            .composer
            .text
            .is_empty());
        let mut second = drafts.open(&project, Composer::default(), None).unwrap();
        assert_ne!(first.token, second.token);
        assert_eq!(second.composer.revision, cleared.composer.revision);
        second = drafts
            .save(
                &second,
                second.composer.revision,
                Composer {
                    text: "b".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(second.history.len(), 1);
        assert_eq!(first.composer.text, "aa");
        let before_clear = second.clone();
        second = drafts
            .save(&second, second.composer.revision, Composer::default())
            .unwrap();
        let restored = drafts.open(&project, Composer::default(), None).unwrap();
        assert!(restored.composer.text.is_empty());
        assert!(
            restored.history.is_empty(),
            "the emptied shared composition is gone"
        );
        // A stale save based on the revision before the clear returns the
        // authoritative cleared draft without resurrecting or erroring.
        let stale = drafts
            .save(
                &before_clear,
                before_clear.composer.revision,
                Composer {
                    text: "stale".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(stale.composer.text.is_empty());
        assert_eq!(stale.composer.revision, second.composer.revision);
        assert!(drafts
            .open(&project, Composer::default(), None)
            .unwrap()
            .composer
            .text
            .is_empty());
        assert_eq!(
            db.conn()
                .query_row("SELECT COUNT(*) FROM sessions", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    /// Owner 2026-10-09: an entry with no data — no text, no file, no chosen
    /// model or mode, nothing waiting — is not kept in `drafts.json`, and its
    /// going still keeps an older composition from being resurrected.
    #[test]
    fn a_composition_holding_nothing_is_not_kept() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        let project = std::env::temp_dir();
        let stored = |drafts: &Drafts| {
            drafts
                .locked(|registry| {
                    Ok(registry
                        .projects
                        .values()
                        .map(|p| p.entries.len())
                        .sum::<usize>())
                })
                .unwrap()
        };
        // A visit, a clear with nothing kept, and an empty save write nothing.
        let visit = drafts.open(&project, Composer::default(), None).unwrap();
        drafts.save(&visit, 0, Composer::default()).unwrap();
        drafts
            .save(
                &visit,
                0,
                Composer {
                    cleared: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(stored(&drafts), 0);
        assert!(!db.jsonl.root().join("drafts.json").exists() || stored(&drafts) == 0);

        // Text kept, then emptied: the entry goes, and a new window does not
        // get the older text back.
        let older = drafts.open(&project, Composer::default(), None).unwrap();
        let older = drafts
            .save(
                &older,
                older.composer.revision,
                Composer {
                    text: "older".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let newer = drafts
            .open(&project, Composer::default(), Some("newer-window".into()))
            .unwrap();
        assert_eq!(newer.composer.text, "older");
        let newer = drafts
            .save(
                &newer,
                newer.composer.revision,
                Composer {
                    text: "newer".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(newer.composer.revision, older.composer.revision + 1);
        let after_clear = drafts
            .save(&newer, newer.composer.revision, Composer::default())
            .unwrap();
        assert_eq!(stored(&drafts), 0, "the emptied entry is gone");
        let fresh = drafts.open(&project, Composer::default(), None).unwrap();
        assert!(fresh.composer.text.is_empty(), "the older text came back");
        assert_eq!(fresh.composer.revision, after_clear.composer.revision);

        // A chosen model alone is data, and is kept.
        let chosen = drafts
            .open(&project, Composer::default(), Some("chosen".into()))
            .unwrap();
        drafts
            .save(
                &chosen,
                chosen.composer.revision,
                Composer {
                    preference_changed: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(stored(&drafts), 1);
        // Written after the clear, it is the newest composition and is
        // restored.
        let fresh = drafts.open(&project, Composer::default(), None).unwrap();
        assert!(fresh.composer.preference_changed);
    }

    /// Owner, 2026-10-16: a damaged `drafts.json` refused every window.
    #[test]
    fn a_damaged_registry_is_kept_aside_and_a_window_still_opens() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        std::fs::create_dir_all(db.jsonl.root()).unwrap();
        std::fs::write(db.jsonl.root().join("drafts.json"), "{\"clock\": 4").unwrap();
        let opened = drafts
            .open(&std::env::temp_dir(), Composer::default(), None)
            .unwrap();
        assert!(opened.composer.text.is_empty());
        let kept: Vec<_> = std::fs::read_dir(db.jsonl.root().join("backups"))
            .unwrap()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(
            kept,
            vec!["{\"clock\": 4".to_string()],
            "the damaged words are kept"
        );
    }

    /// A window of the previous build writes an emptied composition as an
    /// entry even after the upgrade took them out; the next write here folds it
    /// away again, and the older words stay unresurrected.
    #[test]
    fn an_empty_entry_written_by_an_older_build_is_folded_at_the_next_write() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        let project = crate::platform::canonical(&std::env::temp_dir()).unwrap();
        let key = crate::capabilities::config::project_key(&project);
        let older = serde_json::json!({
            "clock": 9,
            "projects": { key.clone(): {
                "project": project.to_string_lossy(),
                "generation": 0,
                "entries": [
                    {"token": "words", "order": 3, "composer": {"text": "older words"}},
                    {"token": "gone", "order": 7, "composer": {"text": "", "cleared": true}}
                ]
            }}
        });
        std::fs::create_dir_all(db.jsonl.root()).unwrap();
        std::fs::write(
            db.jsonl.root().join("drafts.json"),
            serde_json::to_vec(&older).unwrap(),
        )
        .unwrap();
        let opened = drafts.open(&project, Composer::default(), None).unwrap();
        assert!(opened.composer.text.is_empty(), "the older words came back");
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(db.jsonl.root().join("drafts.json")).unwrap())
                .unwrap();
        let entries = stored["projects"][&key]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["token"], "words");
        assert_eq!(stored["projects"][&key]["cleared"], 7);
    }

    #[test]
    fn peers_share_workspace_draft_realtime_via_signal_and_isolate_other_projects() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        let p1 = db.jsonl.root().join("project-one");
        let p2 = db.jsonl.root().join("project-two");
        std::fs::create_dir_all(&p1).unwrap();
        std::fs::create_dir_all(&p2).unwrap();

        let a = drafts.open(&p1, Composer::default(), None).unwrap();
        let b = drafts.open(&p1, Composer::default(), None).unwrap();
        let other = drafts.open(&p2, Composer::default(), None).unwrap();
        assert_eq!(a.composer.revision, 0);
        assert_eq!(b.composer.revision, 0);

        // Terminal A types -> signal revision increments for p1 only.
        let a = drafts
            .save(
                &a,
                0,
                Composer {
                    text: "hello from A".into(),
                    cursor: 12,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(a.composer.revision, 1);
        let sig1 = drafts.read_signal(&p1).unwrap();
        assert_eq!(
            sig1,
            DraftSignal {
                generation: 0,
                revision: 1,
                session: None
            }
        );
        assert_eq!(drafts.read_signal(&p2).unwrap().revision, 0);

        // Terminal B fetches via open() and sees A's composition immediately.
        let b_synced = drafts
            .open(&p1, Composer::default(), Some(b.token.clone()))
            .unwrap();
        assert_eq!(b_synced.composer.text, "hello from A");
        assert_eq!(b_synced.composer.revision, 1);

        // If B had an older base=0 concurrent save, it does not clobber A or error;
        // it receives the authoritative draft at revision 1.
        let b_race = drafts
            .save(
                &b,
                0,
                Composer {
                    text: "stale B".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(b_race.composer.text, "hello from A");
        assert_eq!(b_race.composer.revision, 1);
        assert!(drafts
            .open(&p2, Composer::default(), Some(other.token))
            .unwrap()
            .composer
            .text
            .is_empty());

        // Legacy 8-byte .gen files remain readable via read_signal.
        let p3 = db.jsonl.root().join("project-legacy-gen");
        std::fs::create_dir_all(&p3).unwrap();
        let canon3 = crate::platform::canonical(&p3).unwrap();
        let key3 = crate::project::project_key(&canon3);
        let gen3 = Drafts::signal_path(db.jsonl.root(), &key3);
        std::fs::create_dir_all(gen3.parent().unwrap()).unwrap();
        std::fs::write(&gen3, 7u64.to_le_bytes()).unwrap();
        assert_eq!(
            drafts.read_signal(&p3).unwrap(),
            DraftSignal {
                generation: 7,
                revision: 0,
                session: None
            }
        );
    }

    #[test]
    fn clearing_shared_draft_updates_signal_revision_and_preserves_promoted_session() {
        let db = super::super::Db::memory().unwrap();
        let drafts = Drafts::new(db.jsonl.root());
        let project = db.jsonl.root().join("project-clear-signal");
        std::fs::create_dir_all(&project).unwrap();

        let opened = drafts.open(&project, Composer::default(), None).unwrap();
        let saved = drafts
            .save(
                &opened,
                0,
                Composer {
                    text: "first prompt".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let committed = db.promote(&saved, Vec::new()).unwrap();
        assert_eq!(
            drafts.read_signal(&project).unwrap(),
            DraftSignal {
                generation: 1,
                revision: 0,
                session: Some(committed.meta.id),
            }
        );

        let peer_a = drafts.open(&project, Composer::default(), None).unwrap();
        let peer_b = drafts.open(&project, Composer::default(), None).unwrap();
        let peer_a = drafts
            .save(
                &peer_a,
                0,
                Composer {
                    text: "draft v2".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(peer_a.composer.revision, 1);

        let cleared = drafts
            .save(&peer_a, peer_a.composer.revision, Composer::default())
            .unwrap();
        assert_eq!(cleared.composer.revision, 2);
        assert!(cleared.composer.cleared);
        assert_eq!(
            drafts.read_signal(&project).unwrap(),
            DraftSignal {
                generation: 1,
                revision: 2,
                session: Some(committed.meta.id),
            }
        );

        let synced_b = drafts
            .open(&project, Composer::default(), Some(peer_b.token))
            .unwrap();
        assert!(synced_b.composer.text.is_empty());
        assert!(synced_b.composer.cleared);
        assert_eq!(synced_b.composer.revision, 2);
        assert_eq!(synced_b.promoted_session, Some(committed.meta.id));
    }
}
