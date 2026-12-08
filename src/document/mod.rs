//! open documents and the views on them. one document per path, many views
//! per document; views hold scroll and cursor, never their own text copy.

pub mod watch;

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use resolvase::{Bias, ChangeSet, Encoding, Point, Revision, SavePoint, TextBuffer, TextSnapshot};

use crate::editor::cursor::Selection;
use crate::lsp::Diag;
use crate::syntax::{self, Parsed, Spans};

/// files bigger than this are refused for now.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
/// biggest file opened in the editor. it is read in chunks straight into
/// the buffer, so memory stays about the file's size.
pub const MAX_OPEN: u64 = 1024 * 1024 * 1024;
/// bytes read per chunk when opening.
const CHUNK: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DocumentId(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewId(u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Load {
    Loading,
    Ready,
    Failed(String),
}

pub struct Document {
    pub path: PathBuf,
    pub buffer: TextBuffer,
    pub load: Load,
    /// the file used `\r\n`; new lines follow it.
    pub crlf: bool,
    /// sylven language, from the file extension.
    pub language: Option<&'static str>,
    /// syntax colours, moved along with edits between parses.
    pub spans: Spans,
    /// foldable ranges from the parser, moved along with edits.
    pub folds: Vec<Range<usize>>,
    /// named things from the parser, moved along with edits.
    pub symbols: Vec<syntax::Symbol>,
    /// newest revision sent for colouring, and the part of the text asked
    /// for when the file is too big to colour whole.
    asked: Option<Revision>,
    asked_window: Option<Range<usize>>,
    /// language server diagnostics, moved along with edits.
    pub diags: Vec<Diag>,
    /// text the server is still checking, and whether it stopped there on a
    /// fatal error. moved along with edits.
    pub busy: Vec<(Range<usize>, bool)>,
    /// the last few edits, to move late results onto the text now.
    recent: VecDeque<ChangeSet>,
    /// the file on disk as last read or written; none before that.
    pub disk: Option<Stamp>,
    /// the file changed on disk while this had unsaved edits.
    pub conflict: bool,
    /// the user was warned the file on disk is this now (none: gone); the
    /// next save writes over it only while it still is.
    pub overwrite: Option<Option<Stamp>>,
    /// made with new file and never saved: `path` is only a name.
    pub untitled: bool,
    /// the file at HEAD and the lines changed since.
    pub git: crate::git::State,
    /// changes the agent made that wait to be kept or undone.
    pub agent: Vec<AgentMark>,
}

/// one change the agent made: where its text is now, and what it replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMark {
    pub range: Range<usize>,
    pub old: String,
}

/// `text` with every mark's change put back, the marks in text order and
/// apart. what the file was before the agent's changes still waiting.
pub fn before_agent(text: &str, marks: &[AgentMark]) -> Option<String> {
    let mut out = text.to_owned();
    let mut sorted: Vec<&AgentMark> = marks.iter().collect();
    sorted.sort_by_key(|m| std::cmp::Reverse(m.range.start));
    let mut floor = usize::MAX;
    for m in sorted {
        if m.range.end > floor
            || m.range.end > out.len()
            || !out.is_char_boundary(m.range.start)
            || !out.is_char_boundary(m.range.end)
        {
            return None;
        }
        out.replace_range(m.range.clone(), &m.old);
        floor = m.range.start;
    }
    Some(out)
}

/// the marks for `now` against `base`, by whole lines.
pub fn agent_marks(base: &str, now: &str) -> Vec<AgentMark> {
    let starts = |s: &str| {
        let mut v = vec![0];
        v.extend(s.match_indices('\n').map(|(i, _)| i + 1));
        if *v.last().unwrap_or(&0) != s.len() {
            v.push(s.len());
        }
        v
    };
    let (sa, sb) = (starts(base), starts(now));
    let at = |v: &[usize], line: usize| v.get(line).copied().unwrap_or(*v.last().unwrap_or(&0));
    crate::git::line_changes(base, now)
        .into_iter()
        .take(500)
        .map(|(a, b)| AgentMark {
            range: at(&sb, b.start)..at(&sb, b.end),
            old: base[at(&sa, a.start)..at(&sa, a.end)].to_owned(),
        })
        .collect()
}

/// what a file on disk looked like, to notice outside changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub modified: Option<SystemTime>,
    pub len: u64,
}

/// the stamp of `path` now, or none when it is gone. runs on the worker.
pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

impl Document {
    /// moves `ranges`, made for the text of `revision`, onto the text now.
    /// false when that text is too old to follow.
    fn catch_up<'a>(
        &self,
        revision: Revision,
        ranges: impl Iterator<Item = &'a mut Range<usize>>,
    ) -> bool {
        if revision == self.buffer.revision() {
            return true;
        }
        let Some(from) = self.recent.iter().position(|set| set.before == revision) else {
            return false;
        };
        for range in ranges {
            for set in self.recent.iter().skip(from) {
                *range = map_range(set, range.clone());
            }
        }
        true
    }

    pub fn name(&self) -> String {
        self.path.file_name().map_or_else(
            || self.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }

    pub fn is_dirty(&self) -> bool {
        !self.buffer.is_saved()
    }

    pub fn line_break(&self) -> &'static str {
        if self.crlf { "\r\n" } else { "\n" }
    }
}

/// one presentation of a document.
#[derive(Clone, Debug)]
pub struct View {
    pub doc: DocumentId,
    /// the agent change whose old text shows under it.
    pub old_shown: Option<usize>,
    /// scroll from the top, in px.
    pub scroll: f32,
    /// scroll from the left, in px.
    pub hscroll: f32,
    /// the caret's line last frame; the caret glides from there.
    pub caret_line: Option<usize>,
    pub sel: Selection,
    /// more carets, past the main one; empty most of the time.
    pub extra: Vec<Selection>,
    /// a box selection being dragged: its first line and x in text space.
    pub column: Option<(usize, f32)>,
    /// folded ranges in this view; the lines after each first one are hidden.
    pub folded: Vec<Range<usize>>,
    /// wrap counts kept between frames.
    pub wrap: crate::editor::rows::WrapCache,
    /// columns lines wrap at, from the last frame; none when not wrapping.
    pub wrap_cols: Option<usize>,
    /// column up and down aim for.
    pub goal: Option<usize>,
    /// ime text not committed yet, and the caret inside it.
    pub preedit: Option<(String, Option<usize>)>,
    /// scroll the caret into sight next frame.
    pub reveal: bool,
    /// lines that fit, from the last frame; for page up and down.
    pub page: usize,
    /// where to put the caret once the text is loaded.
    pub goto: Option<(Point, Encoding)>,
    /// tab stops of the snippet just put in; tab walks them.
    pub snippet: Option<crate::editor::snippet::Session>,
    /// lines drawn last frame; a file too big to colour whole is coloured
    /// around them.
    pub seen: Range<usize>,
}

#[derive(Default)]
pub struct Documents {
    docs: HashMap<DocumentId, Document>,
    views: HashMap<ViewId, View>,
    next: u32,
    /// file types extensions added, beside the bundled ones.
    associations: syntax::Associations,
    /// bumped when diagnostics, symbols, paths or the set of documents
    /// change; text edits show in each buffer's revision. see [`Self::stamp`].
    changes: u64,
}

impl Documents {
    /// open files in `languages` get coloured again, after their grammar
    /// changed.
    pub fn recolour(&mut self, languages: &[&str]) {
        for doc in self.docs.values_mut() {
            if doc.language.is_some_and(|l| languages.contains(&l)) {
                doc.spans.clear();
                doc.asked = None;
            }
        }
    }

    /// takes the file types extensions add now. open files whose language
    /// changes start their colours over.
    /// the language a file at `path` opens in.
    pub fn language_of(&self, path: &Path) -> Option<&'static str> {
        syntax::language_for(path, &self.associations)
    }

    pub fn set_associations(&mut self, associations: syntax::Associations) {
        self.associations = associations;
        for doc in self.docs.values_mut() {
            let language = syntax::language_for(&doc.path, &self.associations);
            if language != doc.language {
                doc.language = language;
                doc.spans.clear();
                doc.asked = None;
            }
        }
    }

    fn take_id(&mut self) -> u32 {
        self.next += 1;
        self.next
    }

    /// the document for `path`, made in `Loading` state if new. true when new,
    /// so the caller knows to start a load.
    pub fn open(&mut self, path: &Path) -> (DocumentId, bool) {
        self.changes += 1;
        if let Some((&id, _)) = self.docs.iter().find(|(_, d)| d.path == path) {
            return (id, false);
        }
        let id = DocumentId(self.take_id());
        self.docs.insert(
            id,
            Document {
                path: path.to_path_buf(),
                buffer: TextBuffer::new(),
                load: Load::Loading,
                crlf: false,
                language: syntax::language_for(path, &self.associations),
                spans: Spans::new(),
                folds: Vec::new(),
                symbols: Vec::new(),
                asked: None,
                asked_window: None,
                diags: Vec::new(),
                busy: Vec::new(),
                agent: Vec::new(),
                recent: VecDeque::new(),
                disk: None,
                conflict: false,
                overwrite: None,
                untitled: false,
                git: crate::git::State::default(),
            },
        );
        (id, true)
    }

    /// a new empty document with no file yet, named `Untitled-n`.
    pub fn new_untitled(&mut self) -> DocumentId {
        self.changes += 1;
        let n = (1..)
            .find(|n| {
                let name = format!("Untitled-{n}");
                !self
                    .docs
                    .values()
                    .any(|d| d.untitled && d.path == Path::new(&name))
            })
            .unwrap_or(1);
        let (id, _) = self.open(Path::new(&format!("Untitled-{n}")));
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.untitled = true;
            doc.load = Load::Ready;
        }
        id
    }

    /// a file or folder was renamed: documents at or under `from` follow it
    /// to `to`, text and edits kept.
    pub fn moved(&mut self, from: &Path, to: &Path) {
        self.changes += 1;
        for doc in self.docs.values_mut() {
            if let Ok(rest) = doc.path.strip_prefix(from) {
                doc.path = if rest.as_os_str().is_empty() {
                    to.to_path_buf()
                } else {
                    to.join(rest)
                };
                doc.language = syntax::language_for(&doc.path, &self.associations);
                doc.spans.clear();
                doc.asked = None;
                // a new path has its own HEAD, asked again on the next save
                doc.git = crate::git::State::default();
            }
        }
    }

    /// documents at or under `path`, for a delete.
    pub fn under(&self, path: &Path) -> Vec<DocumentId> {
        self.docs
            .iter()
            .filter(|(_, d)| d.path.starts_with(path))
            .map(|(&id, _)| id)
            .collect()
    }

    /// gives the document its real file, from save as.
    pub fn set_path(&mut self, id: DocumentId, path: &Path) {
        self.changes += 1;
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.path = path.to_path_buf();
            doc.language = syntax::language_for(path, &self.associations);
            doc.untitled = false;
            doc.disk = None;
            doc.conflict = false;
            doc.overwrite = None;
            doc.spans.clear();
            doc.asked = None;
            doc.git = crate::git::State::default();
        }
    }

    /// one view of each document with unsaved edits, for save all.
    pub fn dirty_views(&self) -> Vec<ViewId> {
        let mut seen: Vec<DocumentId> = Vec::new();
        let mut out = Vec::new();
        let mut views: Vec<(&ViewId, &View)> = self.views.iter().collect();
        views.sort_by_key(|(id, _)| **id);
        for (&id, v) in views {
            if !seen.contains(&v.doc) && self.doc(v.doc).is_some_and(Document::is_dirty) {
                seen.push(v.doc);
                out.push(id);
            }
        }
        out
    }

    pub fn add_view(&mut self, doc: DocumentId) -> ViewId {
        let id = ViewId(self.take_id());
        self.views.insert(
            id,
            View {
                doc,
                scroll: 0.0,
                hscroll: 0.0,
                caret_line: None,
                sel: Selection::default(),
                extra: Vec::new(),
                column: None,
                folded: Vec::new(),
                wrap: crate::editor::rows::WrapCache::default(),
                wrap_cols: None,
                goal: None,
                preedit: None,
                reveal: false,
                page: 20,
                goto: None,
                snippet: None,
                old_shown: None,
                seen: 0..0,
            },
        );
        id
    }

    pub fn doc(&self, id: DocumentId) -> Option<&Document> {
        self.docs.get(&id)
    }

    /// the agent's waiting changes in `id`, to set or take from.
    pub fn agent_marks(&mut self, id: DocumentId) -> Option<&mut Vec<AgentMark>> {
        self.changes += 1;
        self.docs.get_mut(&id).map(|d| &mut d.agent)
    }

    /// a loaded document and one of its views, for edits. none while the
    /// file is loading or failed, so nothing can save over it.
    pub fn editable(&mut self, view: ViewId) -> Option<(&mut Document, &mut View)> {
        let v = self.views.get_mut(&view)?;
        let doc = self.docs.get_mut(&v.doc)?;
        (doc.load == Load::Ready).then_some((doc, v))
    }

    /// applies edits as one undo step and moves every view's selection
    /// along. the acting view's caret lands after the new text.
    pub fn edit(&mut self, view: ViewId, edits: Vec<(Range<usize>, String)>, join: bool) -> bool {
        let Some((doc, _)) = self.editable(view) else {
            return false;
        };
        let mut tx = doc.buffer.transaction().join(join);
        for (range, text) in edits {
            tx = tx.replace(range, text);
        }
        match tx.commit() {
            Ok(set) => {
                self.follow(view, &set);
                true
            }
            Err(_) => false,
        }
    }

    pub fn undo(&mut self, view: ViewId) -> bool {
        let Some((doc, _)) = self.editable(view) else {
            return false;
        };
        let Some(set) = doc.buffer.undo() else {
            return false;
        };
        self.follow(view, &set);
        true
    }

    pub fn redo(&mut self, view: ViewId) -> bool {
        let Some((doc, _)) = self.editable(view) else {
            return false;
        };
        let Some(set) = doc.buffer.redo() else {
            return false;
        };
        self.follow(view, &set);
        true
    }

    fn follow(&mut self, actor: ViewId, set: &ChangeSet) {
        let Some(doc) = self.views.get(&actor).map(|v| v.doc) else {
            return;
        };
        if let Some(d) = self.docs.get_mut(&doc) {
            syntax::follow(&mut d.spans, set);
            for fold in &mut d.folds {
                *fold = map_range(set, fold.clone());
            }
            d.folds.retain(|f| !f.is_empty());
            for symbol in &mut d.symbols {
                symbol.at = set.map(symbol.at, Bias::Right);
            }
            for diag in &mut d.diags {
                diag.range = map_range(set, diag.range.clone());
            }
            for (range, _) in &mut d.busy {
                *range = map_range(set, range.clone());
            }
            for mark in &mut d.agent {
                mark.range = map_range(set, mark.range.clone());
            }
            d.recent.push_back(set.clone());
            if d.recent.len() > RECENT {
                d.recent.pop_front();
            }
        }
        for (&id, v) in self.views.iter_mut().filter(|(_, v)| v.doc == doc) {
            // others stay put when text lands right at their caret
            let bias = if id == actor { Bias::Right } else { Bias::Left };
            for fold in &mut v.folded {
                *fold = map_range(set, fold.clone());
            }
            v.folded.retain(|f| !f.is_empty());
            if let Some(snippet) = &mut v.snippet {
                snippet.follow(set);
            }
            v.sel.anchor = set.map(v.sel.anchor, bias);
            v.sel.head = set.map(v.sel.head, bias);
            for s in &mut v.extra {
                s.anchor = set.map(s.anchor, bias);
                s.head = set.map(s.head, bias);
            }
            if id == actor {
                v.sel.anchor = v.sel.head;
                v.goal = None;
                v.reveal = true;
            }
        }
    }

    /// what a save of `view`'s document writes: path, text, and the state to
    /// mark saved once the write is done. none unless loaded.
    pub fn save_job(
        &mut self,
        view: ViewId,
    ) -> Option<(DocumentId, PathBuf, TextSnapshot, SavePoint)> {
        let id = self.views.get(&view)?.doc;
        let (doc, _) = self.editable(view)?;
        let point = doc.buffer.save_point();
        Some((id, doc.path.clone(), doc.buffer.snapshot(), point))
    }

    /// loaded documents whose current text has not been sent for colours.
    pub fn wanting_colours(&mut self) -> Vec<syntax::Want> {
        let mut out = Vec::new();
        for (&id, doc) in &mut self.docs {
            let Some(language) = doc.language else {
                continue;
            };
            if doc.load != Load::Ready {
                continue;
            }
            let now = doc.buffer.revision();
            let text = doc.buffer.snapshot();
            if text.len() <= syntax::MAX_COLOURED {
                if doc.asked != Some(now) {
                    doc.asked = Some(now);
                    doc.asked_window = None;
                    out.push(syntax::Want {
                        doc: id,
                        language,
                        text,
                        window: None,
                    });
                }
                continue;
            }
            // a big file: colour around what its views show
            let Some(seen) = self
                .views
                .values()
                .filter(|v| v.doc == id && !v.seen.is_empty())
                .map(|v| v.seen.clone())
                .next()
            else {
                continue;
            };
            let covered = doc.asked_window.as_ref().is_some_and(|w| {
                let need = syntax::seen_bytes(&text, &seen);
                w.start <= need.start && need.end <= w.end
            });
            if doc.asked == Some(now) && covered {
                continue;
            }
            let window = syntax::window_for(&text, &seen);
            doc.asked = Some(now);
            doc.asked_window = Some(window.clone());
            out.push(syntax::Want {
                doc: id,
                language,
                text,
                window: Some(window),
            });
        }
        out
    }

    /// colours are back. kept only when they match the text now; older
    /// ones would sit on the wrong text, the moved spans are better.
    pub fn coloured(&mut self, parsed: Parsed) {
        self.changes += 1;
        if let Some(doc) = self.docs.get_mut(&parsed.doc)
            && doc.buffer.revision() == parsed.revision
        {
            doc.spans = parsed.spans;
            doc.folds = parsed.folds;
            doc.symbols = parsed.symbols;
        }
    }

    /// changes when anything the panels show from documents changes: text,
    /// diagnostics, symbols, paths, which are open. cheap: a hash over the
    /// open documents' revisions. lists built from documents rebuild only
    /// when it moves.
    pub fn stamp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.changes.hash(&mut h);
        let mut revs: Vec<_> = self
            .docs
            .iter()
            .map(|(id, d)| (id.0, d.buffer.revision().get()))
            .collect();
        revs.sort_unstable();
        revs.hash(&mut h);
        h.finish()
    }

    /// every open document.
    /// loaded files that have a path, to ask git about.
    pub fn files(&self) -> Vec<(DocumentId, PathBuf)> {
        self.docs
            .iter()
            .filter(|(_, d)| d.load == Load::Ready && !d.untitled)
            .map(|(id, d)| (*id, d.path.clone()))
            .collect()
    }

    /// the file at HEAD came back for `path`; the diff is asked again. an
    /// answer for a path the document no longer has is dropped.
    pub fn set_git_base(&mut self, id: DocumentId, path: &Path, base: Option<std::sync::Arc<str>>) {
        if let Some(doc) = self.docs.get_mut(&id).filter(|d| d.path == path) {
            if base.is_none() {
                doc.git.hunks.clear();
            }
            doc.git.base = base;
            doc.git.asked = None;
        }
    }

    /// documents whose text moved past their last diff, with what the worker
    /// needs. one diff out per document at a time.
    pub fn git_wanted(&mut self) -> Vec<(DocumentId, Revision, TextSnapshot, std::sync::Arc<str>)> {
        let mut out = Vec::new();
        for (id, doc) in &mut self.docs {
            let revision = doc.buffer.revision();
            let Some(base) = &doc.git.base else {
                continue;
            };
            if doc.git.pending || doc.git.asked == Some(revision) {
                continue;
            }
            doc.git.asked = Some(revision);
            doc.git.pending = true;
            out.push((
                *id,
                revision,
                doc.buffer.snapshot(),
                std::sync::Arc::clone(base),
            ));
        }
        out
    }

    /// a diff came back; kept only while the text is still that revision.
    pub fn set_git_hunks(
        &mut self,
        id: DocumentId,
        revision: Revision,
        hunks: Vec<crate::git::Hunk>,
    ) {
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.git.pending = false;
            if doc.buffer.revision() == revision && doc.git.base.is_some() {
                doc.git.hunks = hunks;
            }
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &Document> {
        self.docs.values()
    }

    pub fn all_with_ids(&self) -> impl Iterator<Item = (DocumentId, &Document)> {
        self.docs.iter().map(|(id, d)| (*id, d))
    }

    /// diagnostics made for the text at `revision`, moved onto the text
    /// now through the recent edits. too old to move: dropped, the server
    /// sends fresh ones anyway.
    /// where `at`, an offset in the text of `revision`, is in the text now.
    /// none when that revision is too old to map.
    pub fn map_offset(&self, id: DocumentId, revision: Revision, at: usize) -> Option<usize> {
        let doc = self.docs.get(&id)?;
        if revision == doc.buffer.revision() {
            return Some(at);
        }
        let from = doc.recent.iter().position(|set| set.before == revision)?;
        Some(
            doc.recent
                .iter()
                .skip(from)
                .fold(at, |at, set| set.map(at, Bias::Left)),
        )
    }

    pub fn set_diags(&mut self, id: DocumentId, revision: Revision, mut diags: Vec<Diag>) {
        self.changes += 1;
        let Some(doc) = self.docs.get_mut(&id) else {
            return;
        };
        if !doc.catch_up(revision, diags.iter_mut().map(|d| &mut d.range)) {
            return;
        }
        diags.sort_by_key(|d| (d.range.start, d.severity));
        doc.diags = diags;
    }

    /// what the server is still checking, as of `revision`.
    pub fn set_busy(
        &mut self,
        id: DocumentId,
        revision: Revision,
        mut busy: Vec<(Range<usize>, bool)>,
    ) {
        let Some(doc) = self.docs.get_mut(&id) else {
            return;
        };
        if !doc.catch_up(revision, busy.iter_mut().map(|b| &mut b.0)) {
            return;
        }
        busy.sort_by_key(|b| b.0.start);
        doc.busy = busy;
    }

    /// a save is done. ignored when the document was closed meanwhile.
    pub fn saved(&mut self, id: DocumentId, point: SavePoint) {
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.buffer.mark_saved_at(point);
            doc.conflict = false;
            doc.overwrite = None;
        }
    }

    pub fn mark_conflict(&mut self, id: DocumentId) {
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.conflict = true;
        }
    }

    /// the user was warned the file is `seen` now; the next save writes
    /// over that, and only that.
    pub fn arm_overwrite(&mut self, id: DocumentId, seen: Option<Stamp>) {
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.overwrite = Some(seen);
        }
    }

    pub fn set_disk(&mut self, id: DocumentId, disk: Option<Stamp>) {
        if let Some(doc) = self.docs.get_mut(&id) {
            doc.disk = disk;
        }
    }

    /// open documents with a file, for the disk check.
    pub fn on_disk(&self) -> Vec<(DocumentId, PathBuf, Option<Stamp>)> {
        self.docs
            .iter()
            .filter(|(_, d)| d.load == Load::Ready)
            .map(|(&id, d)| (id, d.path.clone(), d.disk))
            .collect()
    }

    /// the file changed on disk. true when the document should reload,
    /// false when it has edits of its own and is marked in conflict.
    pub fn changed_on_disk(&mut self, id: DocumentId) -> bool {
        let Some(doc) = self.docs.get_mut(&id) else {
            return false;
        };
        if doc.is_dirty() {
            doc.conflict = true;
            // a new change: an earlier warning no longer covers it
            doc.overwrite = None;
            return false;
        }
        true
    }

    /// puts the text read back from disk in, as one undoable edit. carets
    /// keep their line and column.
    pub fn reload(&mut self, id: DocumentId, text: &str, disk: Option<Stamp>) {
        self.changes += 1;
        let Some(doc) = self.docs.get_mut(&id) else {
            return;
        };
        if doc.is_dirty() {
            // typed into while the read was out: don't throw that away
            doc.conflict = true;
            return;
        }
        let old = doc.buffer.snapshot();
        let place = |at: usize| old.point(at, Encoding::Utf32).ok();
        let carets: Vec<(ViewId, Option<Point>, Option<Point>)> = self
            .views
            .iter()
            .filter(|(_, v)| v.doc == id)
            .map(|(&vid, v)| (vid, place(v.sel.anchor), place(v.sel.head)))
            .collect();
        let doc = self.docs.get_mut(&id).expect("checked above");
        let len = doc.buffer.len();
        let Ok(set) = doc.buffer.transaction().replace(0..len, text).commit() else {
            return;
        };
        doc.buffer.break_join();
        let point = doc.buffer.save_point();
        doc.buffer.mark_saved_at(point);
        doc.crlf = text.contains("\r\n");
        doc.disk = disk;
        doc.conflict = false;
        doc.spans.clear();
        doc.diags.clear();
        doc.recent.push_back(set);
        if doc.recent.len() > RECENT {
            doc.recent.pop_front();
        }
        let new = doc.buffer.snapshot();
        let back =
            |p: Option<Point>| p.map_or(0, |p| crate::lsp::offset_near(&new, p, Encoding::Utf32));
        for (vid, anchor, head) in carets {
            if let Some(v) = self.views.get_mut(&vid) {
                v.sel = Selection {
                    anchor: back(anchor),
                    head: back(head),
                };
                v.extra.clear();
                v.goal = None;
            }
        }
    }

    #[cfg(test)]
    pub fn doc_mut_for_test(&mut self, id: DocumentId) -> &mut Document {
        self.docs.get_mut(&id).expect("document")
    }

    pub fn view(&self, id: ViewId) -> Option<&View> {
        self.views.get(&id)
    }

    pub fn view_mut(&mut self, id: ViewId) -> Option<&mut View> {
        self.views.get_mut(&id)
    }

    pub fn doc_of(&self, view: ViewId) -> Option<&Document> {
        self.view(view).and_then(|v| self.doc(v.doc))
    }

    pub fn any_dirty(&self) -> bool {
        self.docs.values().any(Document::is_dirty)
    }

    /// true when this is the last view of a document with unsaved changes;
    /// closing it would drop work.
    pub fn close_loses_work(&self, view: ViewId) -> bool {
        let Some(v) = self.view(view) else {
            return false;
        };
        let others = self
            .views
            .iter()
            .any(|(&id, o)| id != view && o.doc == v.doc);
        !others && self.doc(v.doc).is_some_and(Document::is_dirty)
    }

    /// drops a view, and its document when no view is left.
    pub fn close_view(&mut self, view: ViewId) {
        self.changes += 1;
        let Some(v) = self.views.remove(&view) else {
            return;
        };
        if !self.views.values().any(|o| o.doc == v.doc) {
            self.docs.remove(&v.doc);
        }
    }

    /// result of a load job. ignored when the document was closed meanwhile.
    pub fn loaded(&mut self, id: DocumentId, result: Result<String, String>) {
        self.loaded_text(id, result.map(Loaded::from));
    }

    /// takes a file read and built on the worker.
    pub fn loaded_text(&mut self, id: DocumentId, result: Result<Loaded, String>) {
        self.changes += 1;
        let Some(doc) = self.docs.get_mut(&id) else {
            return;
        };
        match result {
            Ok(loaded) => {
                doc.crlf = loaded.crlf;
                doc.buffer = loaded.buffer;
                doc.load = Load::Ready;
            }
            Err(why) => doc.load = Load::Failed(why),
        }
    }
}

/// a file's text made into a buffer, off the ui thread: 18 ms on 57 MB.
pub struct Loaded {
    pub buffer: TextBuffer,
    /// lines end in `\r\n`; saves keep it.
    pub crlf: bool,
}

impl From<String> for Loaded {
    fn from(text: String) -> Self {
        Self {
            crlf: text.contains("\r\n"),
            buffer: TextBuffer::from_text(&text),
        }
    }
}

/// reads `path` and builds its buffer, a chunk at a time, so the text is
/// never held twice. runs on the worker. refuses files past [`MAX_OPEN`]
/// and non UTF-8 ones, like [`read_text`].
pub fn read_loaded(path: &Path) -> Result<Loaded, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("not a regular file".to_owned());
    }
    read_chunks(file, CHUNK, MAX_OPEN)
}

/// the buffer from `source`, `chunk` bytes at a time, at most `cap` bytes.
/// a char split between two reads waits for the rest.
fn read_chunks(source: impl std::io::Read, chunk: usize, cap: u64) -> Result<Loaded, String> {
    use std::io::Read;

    // read through the cap: the size can change after a check, and some
    // special files report none
    let mut source = source.take(cap + 1);
    let mut builder = resolvase::TextBuilder::new();
    let mut carry: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut crlf = false;
    let mut last_cr = false;
    loop {
        let mut buf = std::mem::take(&mut carry);
        let start = buf.len();
        buf.resize(start + chunk, 0);
        let mut filled = start;
        while filled < buf.len() {
            match source.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let read = filled - start;
        total += read as u64;
        if total > cap {
            return Err(format!("file is over {} MiB", cap / 1024 / 1024));
        }
        buf.truncate(filled);
        let at_end = read == 0;
        let valid = match std::str::from_utf8(&buf) {
            Ok(_) => buf.len(),
            // a char cut by the read: keep its start for the next one
            Err(e) if e.error_len().is_none() && !at_end => e.valid_up_to(),
            Err(_) => return Err("not UTF-8 text".to_owned()),
        };
        carry = buf.split_off(valid);
        if !buf.is_empty() {
            crlf |= (last_cr && buf[0] == b'\n') || buf.windows(2).any(|w| w == b"\r\n");
            last_cr = buf.last() == Some(&b'\r');
            let text = String::from_utf8(buf).map_err(|_| "not UTF-8 text".to_owned())?;
            builder.push(text);
        }
        if at_end {
            break;
        }
    }
    Ok(Loaded {
        crlf,
        buffer: builder.finish(),
    })
}

/// reads a text file. runs on the worker. refuses big and non UTF-8 files
/// instead of guessing, so nothing gets mangled.
pub fn read_text(path: &Path) -> Result<String, String> {
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("not a regular file".to_owned());
    }
    // read through a cap: the size can change after the check, and some
    // special files report none
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(format!("file is over {} MiB", MAX_FILE / 1024 / 1024));
    }
    String::from_utf8(bytes).map_err(|_| "not UTF-8 text".to_owned())
}

/// edits kept per document for moving late results.
const RECENT: usize = 64;

/// a range through an edit; text typed at its edges stays outside.
fn map_range(set: &ChangeSet, range: Range<usize>) -> Range<usize> {
    let start = set.map(range.start, Bias::Right);
    let end = set.map(range.end, Bias::Left).max(start);
    start..end
}

/// writes `text` over `path` without ever leaving half a file: a temp file
/// next to it, flushed to disk, then renamed over. the old file keeps its
/// place until the new one is whole. runs on the worker.
pub fn write_atomic(path: &Path, text: &TextSnapshot) -> Result<(), String> {
    use std::io::Write;

    // a link is saved through: write its target and keep the link
    let target;
    let path = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            target = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
            target.as_path()
        }
        _ => path,
    };
    let name = path
        .file_name()
        .ok_or_else(|| "no file name".to_owned())?
        .to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.ligase-save"));
    let result = (|| {
        let file = std::fs::File::create(&temp)?;
        let mut out = std::io::BufWriter::new(file);
        for chunk in text.chunks(0..text.len()).into_iter().flatten() {
            out.write_all(chunk.as_bytes())?;
        }
        let file = out
            .into_inner()
            .map_err(std::io::IntoInnerError::into_error)?;
        // keep the old file's permissions, like read-only bits
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_marks_put_back_give_the_file_before() {
        let base = "fn a() {}\nfn b() {}\nfn c() {}\nlast\n";
        let now = "fn a() {}\nfn b2() {\n    x\n}\nfn c() {}\n";
        let marks = agent_marks(base, now);
        assert_eq!(marks.len(), 2, "{marks:?}");
        // the changed function, then the line that went
        assert_eq!(&now[marks[0].range.clone()], "fn b2() {\n    x\n}\n");
        assert_eq!(marks[0].old, "fn b() {}\n");
        assert!(marks[1].range.is_empty());
        assert_eq!(marks[1].old, "last\n");
        assert_eq!(before_agent(now, &marks).as_deref(), Some(base));
        // a kept change is part of the file before the next ones
        assert_eq!(
            before_agent(now, &marks[1..]).as_deref(),
            Some("fn a() {}\nfn b2() {\n    x\n}\nfn c() {}\nlast\n")
        );
    }

    #[test]
    fn marks_that_overlap_or_run_past_are_refused() {
        let m = |r: std::ops::Range<usize>| AgentMark {
            range: r,
            old: String::new(),
        };
        assert!(before_agent("abcdef", &[m(0..4), m(2..5)]).is_none());
        assert!(before_agent("abc", &[m(1..9)]).is_none());
        assert!(before_agent("가", &[m(1..2)]).is_none(), "mid char");
    }

    #[test]
    fn untitled_files_get_free_names_and_a_real_path_later() {
        let mut docs = Documents::default();
        let a = docs.new_untitled();
        let b = docs.new_untitled();
        assert_eq!(docs.doc(a).unwrap().name(), "Untitled-1");
        assert_eq!(docs.doc(b).unwrap().name(), "Untitled-2");
        assert_eq!(docs.doc(a).unwrap().load, Load::Ready);
        let view = docs.add_view(a);
        docs.edit(view, vec![(0..0, "fn x() {}".to_owned())], false);
        assert_eq!(docs.dirty_views(), vec![view]);
        docs.set_path(a, Path::new("d/x.rs"));
        let d = docs.doc(a).unwrap();
        assert!(!d.untitled);
        assert_eq!(d.language, Some("rust"));
    }

    #[test]
    fn reload_keeps_the_caret_place_and_can_be_undone() {
        let mut docs = Documents::default();
        let (doc, _) = docs.open(Path::new("r.txt"));
        let view = docs.add_view(doc);
        docs.loaded(doc, Ok("ab\ncd".to_owned()));
        docs.view_mut(view).unwrap().sel = Selection::caret(4);
        assert!(docs.changed_on_disk(doc));
        docs.reload(doc, "new\nwxyz", None);
        let d = docs.doc(doc).unwrap();
        assert_eq!(d.buffer.text().to_string(), "new\nwxyz");
        assert!(!d.is_dirty());
        assert_eq!(docs.view(view).unwrap().sel, Selection::caret(5));
        assert!(docs.undo(view));
        assert_eq!(docs.doc(doc).unwrap().buffer.text().to_string(), "ab\ncd");
        assert!(docs.doc(doc).unwrap().is_dirty());
    }

    #[test]
    fn dirty_document_is_not_reloaded() {
        let mut docs = Documents::default();
        let (doc, _) = docs.open(Path::new("r.txt"));
        let view = docs.add_view(doc);
        docs.loaded(doc, Ok("ab".to_owned()));
        docs.edit(view, vec![(0..0, "x".to_owned())], false);
        assert!(!docs.changed_on_disk(doc));
        assert!(docs.doc(doc).unwrap().conflict);
        docs.reload(doc, "other", None);
        assert_eq!(docs.doc(doc).unwrap().buffer.text().to_string(), "xab");
    }

    #[test]
    fn one_document_per_path_many_views() {
        let mut docs = Documents::default();
        let (a, new) = docs.open(Path::new("a.rs"));
        assert!(new);
        let (again, new) = docs.open(Path::new("a.rs"));
        assert_eq!(a, again);
        assert!(!new);
        let v1 = docs.add_view(a);
        let v2 = docs.add_view(a);
        docs.loaded(a, Ok("fn main() {}\n".into()));
        assert_eq!(docs.doc_of(v2).unwrap().load, Load::Ready);
        docs.close_view(v1);
        assert!(docs.doc(a).is_some());
        docs.close_view(v2);
        assert!(docs.doc(a).is_none());
    }

    #[test]
    fn last_view_of_dirty_doc_guards_close() {
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("a.rs"));
        let v1 = docs.add_view(a);
        let v2 = docs.add_view(a);
        docs.loaded(a, Ok("x".into()));
        assert!(docs.edit(v1, vec![(1..1, "y".into())], false));
        assert!(!docs.close_loses_work(v1));
        docs.close_view(v1);
        assert!(docs.close_loses_work(v2));
    }

    #[test]
    fn late_load_for_closed_doc_is_dropped() {
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("a.rs"));
        let v = docs.add_view(a);
        docs.close_view(v);
        docs.loaded(a, Ok("x".into()));
        assert!(docs.doc(a).is_none());
    }

    #[test]
    fn edits_move_every_view() {
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("a.rs"));
        let v1 = docs.add_view(a);
        let v2 = docs.add_view(a);
        assert!(
            !docs.edit(v1, vec![(0..0, "x".into())], false),
            "not loaded yet"
        );
        docs.loaded(a, Ok("hello".into()));
        docs.view_mut(v2).unwrap().sel = Selection::caret(5);
        docs.view_mut(v1).unwrap().sel = Selection::caret(5);
        assert!(docs.edit(v1, vec![(5..5, "!".into())], true));
        assert_eq!(docs.view(v1).unwrap().sel, Selection::caret(6));
        assert_eq!(
            docs.view(v2).unwrap().sel,
            Selection::caret(5),
            "other view stays"
        );
        assert!(docs.edit(v2, vec![(0..0, ">".into())], false));
        assert_eq!(docs.view(v1).unwrap().sel, Selection::caret(7));
        assert!(docs.undo(v1));
        assert_eq!(docs.doc(a).unwrap().buffer.text().to_string(), "hello!");
    }

    #[test]
    fn chunked_reads_give_the_same_text_wherever_chars_split() {
        let text = "가나다 e\u{301} 😀\r\nline two\nend";
        for chunk in 1..=7 {
            let loaded = read_chunks(text.as_bytes(), chunk, MAX_OPEN).expect("reads");
            assert_eq!(loaded.buffer.text().to_string(), text, "chunk {chunk}");
            assert!(loaded.crlf, "chunk {chunk}");
        }
    }

    #[test]
    fn crlf_split_between_two_reads_is_seen() {
        let loaded = read_chunks(&b"ab\r\ncd"[..], 3, MAX_OPEN).expect("reads");
        assert!(loaded.crlf);
        let loaded = read_chunks(&b"ab\rcd\n"[..], 3, MAX_OPEN).expect("reads");
        assert!(!loaded.crlf, "a lone cr and a lone lf are not crlf");
    }

    #[test]
    fn bad_or_cut_utf8_and_files_past_the_cap_are_refused() {
        assert!(read_chunks(&b"ok\xffno"[..], 4, MAX_OPEN).is_err());
        // a char cut by the end of the file, not by a read
        assert!(read_chunks(&"가".as_bytes()[..2], 1, MAX_OPEN).is_err());
        let err = read_chunks(&[b'x'; 100][..], 16, 64)
            .err()
            .expect("refused");
        assert!(err.starts_with("file is over"), "{err}");
        assert!(
            read_chunks(&[b'x'; 64][..], 16, 64).is_ok(),
            "exactly the cap"
        );
        let empty = read_chunks(&b""[..], 16, 64).expect("reads");
        assert!(empty.buffer.text().is_empty() && !empty.crlf);
    }

    #[test]
    fn save_writes_whole_file_and_marks_saved() {
        let dir = std::env::temp_dir().join(format!("ligase-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\r\n").unwrap();
        let mut docs = Documents::default();
        let (a, _) = docs.open(&path);
        let v = docs.add_view(a);
        docs.loaded(a, read_text(&path));
        assert!(docs.doc(a).unwrap().crlf);
        docs.edit(v, vec![(0..3, "new".into())], false);
        let (id, at, text, point) = docs.save_job(v).unwrap();
        docs.edit(v, vec![(0..0, "more ".into())], false);
        write_atomic(&at, &text).unwrap();
        docs.saved(id, point);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\r\n");
        assert!(docs.doc(a).unwrap().is_dirty(), "edit after the snapshot");
        docs.undo(v);
        assert!(!docs.doc(a).unwrap().is_dirty());
        assert!(!dir.join(".a.txt.ligase-save").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn colours_asked_once_per_revision_and_kept_only_when_current() {
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("a.rs"));
        let (_txt, _) = docs.open(Path::new("notes.txt"));
        let v = docs.add_view(a);
        assert!(docs.wanting_colours().is_empty(), "still loading");
        docs.loaded(a, Ok("fn x() {}".into()));
        let asked = docs.wanting_colours();
        assert_eq!(asked.len(), 1, "only the file with a language");
        assert!(docs.wanting_colours().is_empty());
        let old = asked[0].text.revision();
        docs.edit(v, vec![(0..0, " ".into())], false);
        docs.coloured(Parsed {
            doc: a,
            revision: old,
            spans: vec![(0..2, sylven::HighlightKind::Keyword)],
            folds: Vec::new(),
            symbols: Vec::new(),
        });
        assert!(docs.doc(a).unwrap().spans.is_empty(), "stale parse dropped");
        let now = docs.wanting_colours()[0].text.revision();
        docs.coloured(Parsed {
            doc: a,
            revision: now,
            spans: vec![(1..3, sylven::HighlightKind::Keyword)],
            folds: Vec::new(),
            symbols: Vec::new(),
        });
        assert_eq!(docs.doc(a).unwrap().spans.len(), 1);
    }

    #[test]
    fn a_big_file_is_coloured_around_its_view_and_asked_again_off_it() {
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("big.rs"));
        let v = docs.add_view(a);
        let line = "let value = compute(alpha, beta) + other; // note\n";
        let big = line.repeat(syntax::MAX_COLOURED / line.len() + 1000);
        docs.loaded(a, Ok(big));
        assert!(docs.wanting_colours().is_empty(), "nothing drawn yet");
        docs.view_mut(v).unwrap().seen = 1000..1040;
        let asked = docs.wanting_colours();
        let window = asked[0].window.clone().expect("a window, not the file");
        let text = &asked[0].text;
        assert!(window.start <= text.line_start(1000).unwrap());
        assert!(window.end >= text.line_start(1040).unwrap());
        assert!(window.len() < 1024 * 1024);
        // a small scroll stays inside, a jump far away asks again
        docs.view_mut(v).unwrap().seen = 1100..1140;
        assert!(docs.wanting_colours().is_empty());
        docs.view_mut(v).unwrap().seen = 60_000..60_040;
        let far = docs.wanting_colours();
        assert!(far[0].window.as_ref().unwrap().start > window.end);
    }

    #[test]
    fn late_diagnostics_move_onto_text_now() {
        use crate::lsp::Severity;
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("a.rs"));
        let v = docs.add_view(a);
        docs.loaded(a, Ok("let x = y;".into()));
        let old = docs.doc(a).unwrap().buffer.revision();
        docs.edit(v, vec![(0..0, "// hi\n".into())], false);
        let diag = Diag {
            range: 8..9,
            severity: Severity::Error,
            message: "no y".into(),
            extra: None,
        };
        docs.set_diags(a, old, vec![diag.clone()]);
        assert_eq!(docs.doc(a).unwrap().diags[0].range, 14..15);
        // typing in front moves it again
        docs.edit(v, vec![(0..0, "x".into())], false);
        assert_eq!(docs.doc(a).unwrap().diags[0].range, 15..16);
        // a revision never seen is dropped
        let mut stranger = resolvase::TextBuffer::from_text("");
        stranger.insert(0, "zzzzzzz").unwrap();
        for _ in 0..80 {
            docs.edit(v, vec![(0..0, "q".into())], false);
        }
        docs.set_diags(a, old, vec![diag]);
        assert_eq!(
            docs.doc(a).unwrap().diags[0].range.start,
            15 + 80,
            "kept the moved ones"
        );
    }

    #[test]
    fn failed_load_is_never_saved() {
        let mut docs = Documents::default();
        let (a, _) = docs.open(Path::new("a.rs"));
        let v = docs.add_view(a);
        docs.loaded(a, Err("nope".into()));
        assert!(docs.save_job(v).is_none());
    }

    #[test]
    fn non_utf8_is_refused() {
        let dir = std::env::temp_dir().join(format!("ligase-doc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bad.txt");
        std::fs::write(&file, [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(read_text(&file), Err("not UTF-8 text".to_owned()));
        std::fs::write(&file, "ok").unwrap();
        assert_eq!(read_text(&file).as_deref(), Ok("ok"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
