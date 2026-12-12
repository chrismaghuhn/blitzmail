//! What the mailbox window shows: folder, search, the listed mail ids, the
//! summaries and bodies loaded for them, and the selection. Free of GPUI and
//! SQLite so it can be unit-tested.
//!
//! A load returns the ids of every listed mail (cheap even for 50,000) plus
//! the summaries of a first page; more summaries are fetched as rows scroll
//! into view. Changes (selecting marks read, archiving moves, stars) apply
//! here immediately and are queued as [`Write`]s for the view to persist; the
//! ones the user makes on purpose can be taken back with [`MailboxState::undo`].

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use crate::html::{self, Document};
use crate::models::attachment::Attachment;
use crate::models::{Folder, FolderCounts, MailId, MailSummary};

/// Summaries fetched around the rows on screen: this many rows before…
const MARGIN_BEFORE: usize = 30;
/// …and this many after (scrolling down is more common).
const MARGIN_AFTER: usize = 70;
/// Cached summaries before the cache is trimmed to the rows around the view.
const SUMMARY_CACHE_LIMIT: usize = 5_000;
/// Loaded bodies kept before the body cache is trimmed.
const BODY_CACHE_LIMIT: usize = 256;
/// Changes that `z` can take back, newest last.
const UNDO_LIMIT: usize = 50;

/// A loaded mail body: its text, and the document the reading pane shows
/// (made from the HTML part if there is one).
#[derive(Clone, Debug, PartialEq)]
pub struct Body {
    pub text: String,
    pub document: Arc<Document>,
    /// Whether the document came from HTML.
    pub html: bool,
    /// Whether the sender may load remote images without asking.
    pub images_allowed: bool,
    /// The HTML part wasn't looked for yet (mail cached before BlitzMail
    /// kept HTML): the server has it.
    pub html_unknown: bool,
}

impl Body {
    /// A plain-text body.
    pub fn plain(text: &str) -> Self {
        Self {
            text: text.to_string(),
            document: Arc::new(html::plain(text)),
            html: false,
            images_allowed: false,
            html_unknown: false,
        }
    }
}

/// The mails a row stands for: its conversation in the folder.
fn members_of(mail: &MailSummary) -> Vec<MailId> {
    if mail.members.is_empty() {
        vec![mail.id]
    } else {
        mail.members.iter().map(|member| member.id).collect()
    }
}

/// A load the view should run and hand back to [`MailboxState::apply_load`].
#[derive(Clone, Debug, PartialEq)]
pub struct ListRequest {
    pub folder: Folder,
    pub query: String,
    pub generation: u64,
    /// The selected mail: the first page is loaded around it.
    pub keep: Option<MailId>,
    /// Load the folder counts too.
    pub counts: bool,
    /// Drop every cached summary (a full reload).
    clear: bool,
    /// Writes issued before this request; the result already contains them.
    writes_before: u64,
}

/// What a [`ListRequest`] loaded from the database.
pub struct Load {
    pub ids: Vec<MailId>,
    /// The summaries of [`first_page`].
    pub summaries: Vec<MailSummary>,
    /// If the request asked for them.
    pub counts: Option<[FolderCounts; Folder::ALL.len()]>,
}

/// The ids whose summaries a load fetches right away: a page around the
/// mail that stays selected, or the top of the list.
pub fn first_page(ids: &[MailId], keep: Option<MailId>) -> &[MailId] {
    let anchor = keep
        .and_then(|keep| ids.iter().position(|id| *id == keep))
        .unwrap_or(0);
    &ids[anchor.saturating_sub(MARGIN_BEFORE)..(anchor + MARGIN_AFTER).min(ids.len())]
}

/// A change made in the UI that still has to reach the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    MarkRead(MailId),
    MarkUnread(MailId),
    Star(MailId, bool),
    Move(MailId, Folder),
    /// Snoozed until (Unix seconds), or woken (`None`).
    Snooze(MailId, Option<i64>),
    /// A reminder's mail is done: out of the inbox list.
    Dismiss(MailId),
}

/// A change the user made, with what it replaced.
#[derive(Clone, Debug, PartialEq)]
enum Undo {
    /// The mail as it was before it moved to `to`, and its row then.
    Moved {
        mail: MailSummary,
        row: usize,
        to: Folder,
    },
    /// Marked read or unread: the row and the mails of it that changed.
    Read {
        row: MailId,
        changed: Vec<MailId>,
        unread_before: bool,
    },
    Starred {
        row: MailId,
        changed: Vec<MailId>,
        flagged_before: bool,
    },
    /// Snoozed: the row as it was, and its place.
    Snoozed { mail: MailSummary, row: usize },
}

/// What [`MailboxState::undo`] took back, for the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Undone {
    Moved { subject: String, back_to: Folder },
    Snoozed { subject: String },
    Read { unread: bool },
    Starred { flagged: bool },
}

pub struct MailboxState {
    folder: Folder,
    query: String,
    /// The current folder's mails matching the query, newest first.
    ids: Vec<MailId>,
    /// Summaries of listed (and recently listed) mails. They already include
    /// this window's own changes, so fetched copies never replace them.
    summaries: HashMap<MailId, MailSummary>,
    /// Summaries on their way, or found missing: not requested again.
    requested: HashSet<MailId>,
    /// Index into `ids`.
    selected: Option<usize>,
    /// Selected before its summary arrived: marked read once it does.
    read_when_loaded: Option<MailId>,
    counts: [FolderCounts; Folder::ALL.len()],
    /// Generation of the newest request; results of older ones are dropped.
    generation: u64,
    loading: bool,
    /// `None` while the body is being fetched.
    bodies: HashMap<MailId, Option<Body>>,
    /// Attachments of the mails around the selection; `None` while fetched.
    attachments: HashMap<MailId, Option<Vec<Attachment>>>,
    writes: Vec<Write>,
    writes_issued: u64,
    undo: Vec<Undo>,
}

impl Default for MailboxState {
    fn default() -> Self {
        Self::new()
    }
}

impl MailboxState {
    pub fn new() -> Self {
        Self {
            folder: Folder::Inbox,
            query: String::new(),
            ids: Vec::new(),
            summaries: HashMap::new(),
            requested: HashSet::new(),
            selected: None,
            read_when_loaded: None,
            counts: Default::default(),
            generation: 0,
            loading: true,
            bodies: HashMap::new(),
            attachments: HashMap::new(),
            writes: Vec::new(),
            writes_issued: 0,
            undo: Vec::new(),
        }
    }

    pub fn folder(&self) -> Folder {
        self.folder
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Number of listed mails.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// The row at `ix`, once its summary has been loaded.
    pub fn mail_at(&self, ix: usize) -> Option<&MailSummary> {
        self.summaries.get(self.ids.get(ix)?)
    }

    pub fn counts(&self, folder: Folder) -> FolderCounts {
        self.counts[folder.index()]
    }

    /// Mails in the cache, across all folders.
    pub fn total(&self) -> usize {
        self.counts.iter().map(|counts| counts.total).sum()
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    pub fn selected_id(&self) -> Option<MailId> {
        self.ids.get(self.selected?).copied()
    }

    /// The selected mail, once its summary has been loaded.
    pub fn selected_mail(&self) -> Option<&MailSummary> {
        self.mail_at(self.selected?)
    }

    /// The selected mail's body, once loaded.
    pub fn selected_body(&self) -> Option<&Body> {
        self.bodies.get(&self.selected_id()?)?.as_ref()
    }

    /// The selected mail's attachments (embedded images included), once
    /// loaded.
    pub fn selected_attachments(&self) -> &[Attachment] {
        self.selected_id()
            .and_then(|id| self.attachments.get(&id)?.as_deref())
            .unwrap_or_default()
    }

    fn request(&mut self, counts: bool, clear: bool) -> ListRequest {
        self.generation += 1;
        self.loading = true;
        ListRequest {
            folder: self.folder,
            query: self.query.clone(),
            generation: self.generation,
            keep: self.selected_id(),
            counts,
            clear,
            writes_before: self.writes_issued,
        }
    }

    /// Asks for everything to be loaded again: counts, list, summaries.
    pub fn reload(&mut self) -> ListRequest {
        self.request(true, true)
    }

    /// Asks for the list and counts again after the cache changed beneath
    /// (the sync engine stored mail). Cached summaries stay, except the ones
    /// passed to [`Self::invalidate`].
    pub fn refresh(&mut self) -> ListRequest {
        self.request(true, false)
    }

    /// Forgets cached summaries (and attachment lists: the sync may have
    /// just learned them) that changed in the database. Bodies never change.
    pub fn invalidate(&mut self, ids: &[MailId]) {
        for id in ids {
            self.summaries.remove(id);
            self.requested.remove(id);
            if self.attachments.get(id).is_some_and(Option::is_some) {
                self.attachments.remove(id);
            }
        }
    }

    /// Switches folders. The old rows stay on screen until the load arrives.
    pub fn set_folder(&mut self, folder: Folder) -> Option<ListRequest> {
        if folder == self.folder {
            return None;
        }
        self.folder = folder;
        Some(self.request(false, false))
    }

    pub fn set_query(&mut self, query: &str) -> Option<ListRequest> {
        if query == self.query {
            return None;
        }
        self.query = query.to_string();
        Some(self.request(false, false))
    }

    /// Takes the result of `request`. Results of superseded requests are
    /// ignored. If changes were made while the load ran, its result is
    /// already outdated: nothing is applied and a fresh request is returned,
    /// which the database answers after those changes.
    pub fn apply_load(&mut self, request: &ListRequest, load: Load) -> Option<ListRequest> {
        if request.generation != self.generation {
            return None;
        }
        if request.writes_before != self.writes_issued {
            return Some(self.request(request.counts, request.clear));
        }

        if request.clear {
            self.summaries.clear();
            self.requested.clear();
        }
        for summary in load.summaries {
            self.summaries.entry(summary.id).or_insert(summary);
        }
        if let Some(counts) = load.counts {
            self.counts = counts;
        }

        // Keep the selected mail if it is still listed; otherwise select the
        // newest. Neither marks anything as read.
        let keep = self.selected_id();
        self.ids = load.ids;
        self.loading = false;
        self.read_when_loaded = None;
        self.selected = if self.ids.is_empty() {
            None
        } else {
            let kept = keep.and_then(|keep| self.ids.iter().position(|id| *id == keep));
            Some(kept.unwrap_or(0))
        };
        None
    }

    /// Summaries to fetch for the rows `visible` on screen (plus a margin),
    /// unless they are cached or already requested.
    pub fn summaries_to_fetch(&mut self, visible: Range<usize>) -> Vec<MailId> {
        let start = visible.start.saturating_sub(MARGIN_BEFORE);
        let end = (visible.end + MARGIN_AFTER).min(self.ids.len());
        if start >= end {
            return Vec::new();
        }
        if self.summaries.len() > SUMMARY_CACHE_LIMIT {
            let keep: HashSet<MailId> = self.ids[start..end]
                .iter()
                .copied()
                .chain(self.selected_id())
                .collect();
            self.summaries.retain(|id, _| keep.contains(id));
        }
        let wanted: Vec<MailId> = self.ids[start..end]
            .iter()
            .copied()
            .filter(|id| !self.summaries.contains_key(id) && !self.requested.contains(id))
            .collect();
        self.requested.extend(&wanted);
        wanted
    }

    /// Stores fetched summaries. Ids that came back empty stay requested, so
    /// they are not asked for again and again.
    pub fn insert_summaries(&mut self, requested: &[MailId], summaries: Vec<MailSummary>) {
        for summary in summaries {
            self.summaries.entry(summary.id).or_insert(summary);
        }
        for id in requested {
            if self.summaries.contains_key(id) {
                self.requested.remove(id);
            }
        }
        if let Some(id) = self.read_when_loaded
            && self.summaries.contains_key(&id)
        {
            self.read_when_loaded = None;
            if self.selected_id() == Some(id) {
                self.mark_read(id);
            }
        }
    }

    /// Forgets requests that failed, so they are made again later.
    pub fn forget_requests(&mut self, ids: &[MailId]) {
        for id in ids {
            self.requested.remove(id);
        }
    }

    pub fn select_next(&mut self) -> bool {
        self.select_index(self.selected.map_or(0, |ix| ix + 1))
    }

    pub fn select_prev(&mut self) -> bool {
        self.select_index(self.selected.map_or(0, |ix| ix.saturating_sub(1)))
    }

    pub fn select_first(&mut self) -> bool {
        self.select_index(0)
    }

    pub fn select_last(&mut self) -> bool {
        self.select_index(self.ids.len().saturating_sub(1))
    }

    /// Selects the row at `ix` (clamped) because the user asked for it, which
    /// also marks the mail as read. Returns whether the selection moved.
    pub fn select_index(&mut self, ix: usize) -> bool {
        let Some(last) = self.ids.len().checked_sub(1) else {
            return false;
        };
        let ix = ix.min(last);
        let moved = self.selected != Some(ix);
        self.selected = Some(ix);

        let id = self.ids[ix];
        if self.summaries.contains_key(&id) {
            self.read_when_loaded = None;
            self.mark_read(id);
        } else {
            self.read_when_loaded = Some(id);
        }
        moved
    }

    fn mark_read(&mut self, id: MailId) {
        self.set_unread_of(id, false);
    }

    /// Moves the selected mail to the archive and opens the one that takes
    /// its place. `None` if nothing is selected, its summary has not arrived
    /// yet, it is archived already, or it is sent mail: that stays in Sent
    /// (at Gmail, moving it would take its "sent" label away).
    pub fn archive_selected(&mut self) -> Option<MailSummary> {
        self.move_selected(Folder::Archive)
    }

    /// Moves the selected mail to the trash, like [`Self::archive_selected`].
    pub fn delete_selected(&mut self) -> Option<MailSummary> {
        self.move_selected(Folder::Trash)
    }

    fn move_selected(&mut self, to: Folder) -> Option<MailSummary> {
        let ix = self.selected?;
        let id = self.ids[ix];
        let mail = self.summaries.get(&id)?;
        // A due reminder's mail (from Sent) is just done.
        if mail.reminded && mail.folder != self.folder {
            let mut done = mail.clone();
            done.reminded = false;
            self.summaries.insert(id, done.clone());
            self.ids.remove(ix);
            self.push_write(Write::Dismiss(id));
            self.selected = None;
            self.select_index(ix);
            return Some(done);
        }
        if mail.folder == to || (to == Folder::Archive && mail.folder == Folder::Sent) {
            return None;
        }
        let before = mail.clone();
        self.set_folder_of(id, to);
        self.ids.remove(ix);
        // The whole conversation in this folder goes.
        for member in members_of(&before) {
            self.push_write(Write::Move(member, to));
        }
        self.remember(Undo::Moved {
            mail: before,
            row: ix,
            to,
        });
        self.selected = None;
        self.select_index(ix);
        self.summaries.get(&id).cloned()
    }

    /// Snoozes the selected row (its whole conversation) until `until`:
    /// out of the list, back on top then. `None` outside the inbox.
    pub fn snooze_selected(&mut self, until: i64) -> Option<MailSummary> {
        let ix = self.selected?;
        let id = self.ids[ix];
        let mail = self.summaries.get(&id)?.clone();
        if mail.folder != Folder::Inbox || self.folder != Folder::Inbox {
            return None;
        }
        self.ids.remove(ix);
        for member in members_of(&mail) {
            self.push_write(Write::Snooze(member, Some(until)));
        }
        self.remember(Undo::Snoozed {
            mail: mail.clone(),
            row: ix,
        });
        self.selected = None;
        self.select_index(ix);
        Some(mail)
    }

    /// Marks the selected mail unread, or read if it is unread. Returns
    /// whether it is unread now.
    pub fn toggle_unread_selected(&mut self) -> Option<bool> {
        let id = self.selected_id()?;
        let unread_before = self.summaries.get(&id)?.unread;
        let changed = self.set_unread_of(id, !unread_before);
        self.remember(Undo::Read {
            row: id,
            changed,
            unread_before,
        });
        Some(!unread_before)
    }

    /// Stars the selected mail, or takes its star away. Returns whether it
    /// is starred now.
    pub fn toggle_star_selected(&mut self) -> Option<bool> {
        let id = self.selected_id()?;
        let flagged_before = self.summaries.get(&id)?.flagged;
        let changed = self.set_flagged_of(id, !flagged_before);
        self.remember(Undo::Starred {
            row: id,
            changed,
            flagged_before,
        });
        Some(!flagged_before)
    }

    /// Takes back the newest change made by archiving, deleting, marking
    /// read or unread, or starring. A mail moved back reappears in its old
    /// row, selected.
    pub fn undo(&mut self) -> Option<Undone> {
        Some(match self.undo.pop()? {
            Undo::Moved { mail, row, to } => {
                let (id, back_to) = (mail.id, mail.folder);
                let subject = mail.subject.clone();
                // Evicted from the cache in the meantime: it is where it went.
                self.summaries
                    .entry(id)
                    .or_insert(MailSummary { folder: to, ..mail });
                self.set_folder_of(id, back_to);
                let members = self.summaries.get(&id).map(members_of).unwrap_or(vec![id]);
                for member in members {
                    self.push_write(Write::Move(member, back_to));
                }
                if self.folder == back_to && !self.ids.contains(&id) {
                    let row = row.min(self.ids.len());
                    self.ids.insert(row, id);
                    self.selected = Some(row);
                }
                Undone::Moved { subject, back_to }
            }
            Undo::Snoozed { mail, row } => {
                let id = mail.id;
                let subject = mail.subject.clone();
                for member in members_of(&mail) {
                    self.push_write(Write::Snooze(member, None));
                }
                self.summaries.entry(id).or_insert(mail);
                if self.folder == Folder::Inbox && !self.ids.contains(&id) {
                    let row = row.min(self.ids.len());
                    self.ids.insert(row, id);
                    self.selected = Some(row);
                }
                Undone::Snoozed { subject }
            }
            Undo::Read {
                row,
                changed,
                unread_before,
            } => {
                self.set_members_unread(row, &changed, unread_before);
                Undone::Read {
                    unread: unread_before,
                }
            }
            Undo::Starred {
                row,
                changed,
                flagged_before,
            } => {
                self.set_members_flagged(row, &changed, flagged_before);
                Undone::Starred {
                    flagged: flagged_before,
                }
            }
        })
    }

    fn remember(&mut self, change: Undo) {
        if self.undo.len() == UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push(change);
    }

    /// Moves a cached row (its whole conversation in the folder) to `to`,
    /// counts included.
    fn set_folder_of(&mut self, id: MailId, to: Folder) {
        let Some(mail) = self.summaries.get_mut(&id) else {
            return;
        };
        let from = std::mem::replace(&mut mail.folder, to);
        let total = mail.members.len().max(1);
        let unread = mail.members.iter().filter(|member| member.unread).count();
        let counts = &mut self.counts[from.index()];
        counts.total = counts.total.saturating_sub(total);
        counts.unread = counts.unread.saturating_sub(unread);
        let counts = &mut self.counts[to.index()];
        counts.total += total;
        counts.unread += unread;
    }

    /// Marks a row read (every unread mail of its conversation) or unread
    /// (the row's own mail). Returns the mails that changed.
    fn set_unread_of(&mut self, id: MailId, unread: bool) -> Vec<MailId> {
        let changed: Vec<MailId> = match self.summaries.get(&id) {
            Some(mail) if unread => {
                if mail.members.iter().any(|member| member.unread) {
                    Vec::new()
                } else {
                    vec![id]
                }
            }
            Some(mail) => mail
                .members
                .iter()
                .filter(|member| member.unread)
                .map(|member| member.id)
                .collect(),
            // Not cached (long out of view): the database still gets it.
            None => {
                self.push_write(if unread {
                    Write::MarkUnread(id)
                } else {
                    Write::MarkRead(id)
                });
                return vec![id];
            }
        };
        self.set_members_unread(id, &changed, unread);
        changed
    }

    /// Sets the read state of some mails of a row, counts and writes
    /// included.
    fn set_members_unread(&mut self, row: MailId, changed: &[MailId], unread: bool) {
        if changed.is_empty() {
            return;
        }
        if let Some(mail) = self.summaries.get_mut(&row) {
            let mut flipped = 0;
            for member in &mut mail.members {
                if changed.contains(&member.id) && member.unread != unread {
                    member.unread = unread;
                    flipped += 1;
                }
            }
            if mail.members.is_empty() {
                flipped = usize::from(mail.unread != unread);
            }
            mail.unread = if mail.members.is_empty() {
                unread
            } else {
                mail.members.iter().any(|member| member.unread)
            };
            let counts = &mut self.counts[mail.folder.index()];
            counts.unread = if unread {
                counts.unread + flipped
            } else {
                counts.unread.saturating_sub(flipped)
            };
        }
        for &id in changed {
            self.push_write(if unread {
                Write::MarkUnread(id)
            } else {
                Write::MarkRead(id)
            });
        }
    }

    /// Stars a row (its own mail) or takes every star of its conversation
    /// away. Returns the mails that changed.
    fn set_flagged_of(&mut self, id: MailId, flagged: bool) -> Vec<MailId> {
        let changed: Vec<MailId> = match self.summaries.get(&id) {
            Some(mail) if flagged => {
                if mail
                    .members
                    .iter()
                    .any(|member| member.id == id && member.flagged)
                {
                    Vec::new()
                } else {
                    vec![id]
                }
            }
            Some(mail) => mail
                .members
                .iter()
                .filter(|member| member.flagged)
                .map(|member| member.id)
                .collect(),
            None => vec![id],
        };
        self.set_members_flagged(id, &changed, flagged);
        changed
    }

    fn set_members_flagged(&mut self, row: MailId, changed: &[MailId], flagged: bool) {
        if let Some(mail) = self.summaries.get_mut(&row) {
            for member in &mut mail.members {
                if changed.contains(&member.id) {
                    member.flagged = flagged;
                }
            }
            mail.flagged = if mail.members.is_empty() {
                flagged
            } else {
                mail.members.iter().any(|member| member.flagged)
            };
        }
        for &id in changed {
            self.push_write(Write::Star(id, flagged));
        }
    }

    /// Hands over the writes made since the last call, in order.
    pub fn take_writes(&mut self) -> Vec<Write> {
        std::mem::take(&mut self.writes)
    }

    fn push_write(&mut self, write: Write) {
        self.writes.push(write);
        self.writes_issued += 1;
    }

    /// Bodies to fetch now: the selected mail, the one before and the two
    /// after it, unless already loaded or on their way.
    pub fn bodies_to_fetch(&mut self) -> Vec<MailId> {
        let Some(ix) = self.selected else {
            return Vec::new();
        };
        let window: Vec<MailId> =
            self.ids[ix.saturating_sub(1)..(ix + 3).min(self.ids.len())].to_vec();
        if self.bodies.len() > BODY_CACHE_LIMIT {
            self.bodies
                .retain(|id, body| body.is_none() || window.contains(id));
        }
        let wanted: Vec<MailId> = window
            .into_iter()
            .filter(|id| !self.bodies.contains_key(id))
            .collect();
        for id in &wanted {
            self.bodies.insert(*id, None);
        }
        wanted
    }

    /// Stores fetched bodies. Requested mails that no longer exist get an
    /// empty body, so they are not fetched again and again.
    pub fn insert_bodies(&mut self, requested: &[MailId], bodies: Vec<(MailId, Body)>) {
        for id in requested {
            self.bodies
                .entry(*id)
                .or_insert(None)
                .get_or_insert_with(|| Body::plain(""));
        }
        for (id, body) in bodies {
            self.bodies.insert(id, Some(body));
        }
    }

    /// Replaces a loaded body (its HTML arrived from the server, or images
    /// were allowed). Bodies not loaded (any more) stay so.
    pub fn update_body(&mut self, id: MailId, update: impl FnOnce(&mut Body)) {
        if let Some(Some(body)) = self.bodies.get_mut(&id) {
            update(body);
        }
    }

    /// Forgets a loaded body, so it is fetched again.
    #[cfg(test)]
    pub fn drop_body(&mut self, id: MailId) {
        self.bodies.remove(&id);
    }

    /// Forgets bodies that failed to load, so they are fetched again later.
    pub fn forget_bodies(&mut self, ids: &[MailId]) {
        for id in ids {
            if self.bodies.get(id).is_some_and(Option::is_none) {
                self.bodies.remove(id);
            }
        }
    }

    /// Attachment lists to fetch now: for the mails whose bodies are fetched
    /// (the selection and its neighbours), unless loaded or on their way.
    pub fn attachments_to_fetch(&mut self) -> Vec<MailId> {
        let Some(ix) = self.selected else {
            return Vec::new();
        };
        let window: Vec<MailId> =
            self.ids[ix.saturating_sub(1)..(ix + 3).min(self.ids.len())].to_vec();
        if self.attachments.len() > BODY_CACHE_LIMIT {
            self.attachments
                .retain(|id, found| found.is_none() || window.contains(id));
        }
        let wanted: Vec<MailId> = window
            .into_iter()
            .filter(|id| !self.attachments.contains_key(id))
            .collect();
        for id in &wanted {
            self.attachments.insert(*id, None);
        }
        wanted
    }

    /// Stores fetched attachment lists; requested mails without any get an
    /// empty one.
    pub fn insert_attachments(&mut self, requested: &[MailId], found: Vec<Attachment>) {
        for id in requested {
            self.attachments.insert(*id, Some(Vec::new()));
        }
        for attachment in found {
            if let Some(Some(list)) = self.attachments.get_mut(&attachment.mail) {
                list.push(attachment);
            }
        }
    }

    /// Forgets attachment lists that failed to load.
    pub fn forget_attachments(&mut self, ids: &[MailId]) {
        for id in ids {
            if self.attachments.get(id).is_some_and(Option::is_none) {
                self.attachments.remove(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Local};

    use super::*;
    use crate::models::Contact;
    use crate::models::Member;

    fn summary(id: i64, folder: Folder, subject: &str, unread: bool) -> MailSummary {
        MailSummary {
            id: MailId(id),
            folder,
            from: Contact::new("Lena Hoffmann", "lena@example.com"),
            to: vec![Contact::new("Me", "me@example.com")],
            subject: subject.to_string(),
            preview: String::new(),
            date: Local::now() - Duration::minutes(id),
            unread,
            flagged: false,
            has_attachments: false,
            members: vec![Member {
                id: MailId(id),
                unread,
                flagged: false,
            }],
            thread_size: 1,
            reminded: false,
        }
    }

    fn counts_of(rows: &[MailSummary]) -> [FolderCounts; Folder::ALL.len()] {
        let mut counts = [FolderCounts::default(); Folder::ALL.len()];
        for row in rows {
            counts[row.folder.index()].total += 1;
            counts[row.folder.index()].unread += usize::from(row.unread);
        }
        counts
    }

    fn inbox() -> Vec<MailSummary> {
        vec![
            summary(1, Folder::Inbox, "Quartalsplanung", true),
            summary(2, Folder::Inbox, "Rechnung Dezember", true),
            summary(3, Folder::Inbox, "Mittagessen", true),
            summary(4, Folder::Inbox, "Rechnung November", true),
        ]
    }

    /// What the database would answer for `rows`.
    fn load_of(rows: Vec<MailSummary>, counts: bool) -> Load {
        Load {
            ids: rows.iter().map(|row| row.id).collect(),
            counts: counts.then(|| counts_of(&rows)),
            summaries: rows,
        }
    }

    /// A state that has loaded `inbox()`.
    fn loaded() -> MailboxState {
        let mut state = MailboxState::new();
        let request = state.reload();
        assert_eq!(state.apply_load(&request, load_of(inbox(), true)), None);
        state
    }

    fn selected_id(state: &MailboxState) -> Option<i64> {
        state.selected_mail().map(|mail| mail.id.0)
    }

    #[test]
    fn first_load_selects_newest_without_marking_it_read() {
        let state = loaded();
        assert!(!state.is_loading());
        assert_eq!(selected_id(&state), Some(1));
        assert!(state.selected_mail().unwrap().unread);
        assert_eq!(state.counts(Folder::Inbox).unread, 4);
    }

    #[test]
    fn navigation_clamps_marks_read_and_queues_writes() {
        let mut state = loaded();
        assert!(state.select_next());
        assert!(state.select_last());
        assert!(!state.select_next());
        assert_eq!(selected_id(&state), Some(4));
        assert!(state.select_first());

        assert_eq!(
            state.take_writes(),
            [
                Write::MarkRead(MailId(2)),
                Write::MarkRead(MailId(4)),
                Write::MarkRead(MailId(1)),
            ]
        );
        assert_eq!(state.counts(Folder::Inbox).unread, 1);
        assert!(state.take_writes().is_empty());
    }

    #[test]
    fn archive_moves_the_mail_and_opens_the_next() {
        let mut state = loaded();
        state.select_index(1);
        state.take_writes();

        let archived = state.archive_selected().unwrap();
        assert_eq!((archived.id, archived.folder), (MailId(2), Folder::Archive));
        assert_eq!(selected_id(&state), Some(3));
        assert_eq!(
            state.take_writes(),
            [
                Write::Move(MailId(2), Folder::Archive),
                Write::MarkRead(MailId(3))
            ]
        );
        assert_eq!(
            state.counts(Folder::Inbox),
            FolderCounts {
                total: 3,
                unread: 2
            }
        );
        assert_eq!(
            state.counts(Folder::Archive),
            FolderCounts {
                total: 1,
                unread: 0
            }
        );

        state.select_last();
        state.archive_selected();
        assert_eq!(selected_id(&state), Some(3), "the new last row");
    }

    #[test]
    fn deleting_and_undoing_puts_the_mail_back_in_its_row() {
        let mut state = loaded();
        state.select_index(1);
        state.take_writes();

        let deleted = state.delete_selected().unwrap();
        assert_eq!((deleted.id, deleted.folder), (MailId(2), Folder::Trash));
        assert_eq!(selected_id(&state), Some(3));
        assert_eq!(state.counts(Folder::Trash).total, 1);
        state.take_writes();

        assert_eq!(
            state.undo(),
            Some(Undone::Moved {
                subject: "Rechnung Dezember".into(),
                back_to: Folder::Inbox
            })
        );
        assert_eq!(selected_id(&state), Some(2), "back in its row, selected");
        assert_eq!(state.len(), 4);
        assert_eq!(state.counts(Folder::Inbox).total, 4);
        assert_eq!(state.counts(Folder::Trash).total, 0);
        assert_eq!(state.take_writes(), [Write::Move(MailId(2), Folder::Inbox)]);
        assert_eq!(state.undo(), None);

        // Nothing to delete twice: Trash keeps what it has.
        let request = state.set_folder(Folder::Trash).unwrap();
        state.apply_load(
            &request,
            load_of(vec![summary(9, Folder::Trash, "Weg", false)], false),
        );
        assert!(state.delete_selected().is_none());
    }

    #[test]
    fn conversations_are_read_starred_and_moved_as_one() {
        let mut row = summary(1, Folder::Inbox, "Quartalsplanung", true);
        let member = |id: i64, unread: bool, flagged: bool| Member {
            id: MailId(id),
            unread,
            flagged,
        };
        // The row's mail, an unread older one, and a starred read one.
        row.members = vec![
            member(1, true, false),
            member(11, true, false),
            member(12, false, true),
        ];
        row.flagged = true;
        row.thread_size = 4;
        let mut rows = inbox();
        rows[0] = row;
        let mut state = MailboxState::new();
        let request = state.reload();
        let mut load = load_of(rows, true);
        load.counts = Some({
            let mut counts = [FolderCounts::default(); Folder::ALL.len()];
            counts[Folder::Inbox.index()] = FolderCounts {
                total: 6,
                unread: 5,
            };
            counts
        });
        state.apply_load(&request, load);

        // Reading it reads the whole conversation.
        assert_eq!(state.toggle_unread_selected(), Some(false));
        assert_eq!(
            state.take_writes(),
            [Write::MarkRead(MailId(1)), Write::MarkRead(MailId(11))]
        );
        assert_eq!(state.counts(Folder::Inbox).unread, 3);
        // Unstarring takes every star away; undo puts it back where it was.
        assert_eq!(state.toggle_star_selected(), Some(false));
        assert_eq!(state.take_writes(), [Write::Star(MailId(12), false)]);
        assert_eq!(state.undo(), Some(Undone::Starred { flagged: true }));
        assert_eq!(state.take_writes(), [Write::Star(MailId(12), true)]);

        // Archiving moves all three; undo brings all three back.
        state.archive_selected().unwrap();
        assert_eq!(
            state.take_writes()[..3],
            [
                Write::Move(MailId(1), Folder::Archive),
                Write::Move(MailId(11), Folder::Archive),
                Write::Move(MailId(12), Folder::Archive),
            ],
            "then the next mail opens and is read"
        );
        assert_eq!(state.counts(Folder::Inbox).total, 3);
        assert_eq!(state.counts(Folder::Archive).total, 3);
        state.undo();
        assert_eq!(state.take_writes().len(), 3);
        assert_eq!(state.counts(Folder::Inbox).total, 6);
        assert_eq!(selected_id(&state), Some(1));
    }

    #[test]
    fn read_and_star_toggle_and_undo_in_reverse_order() {
        let mut state = loaded();
        state.take_writes();
        assert_eq!(state.toggle_unread_selected(), Some(false));
        assert_eq!(state.counts(Folder::Inbox).unread, 3);
        assert_eq!(state.toggle_star_selected(), Some(true));
        assert!(state.selected_mail().unwrap().flagged);
        assert_eq!(
            state.take_writes(),
            [Write::MarkRead(MailId(1)), Write::Star(MailId(1), true)]
        );

        assert_eq!(state.undo(), Some(Undone::Starred { flagged: false }));
        assert_eq!(state.undo(), Some(Undone::Read { unread: true }));
        let mail = state.selected_mail().unwrap();
        assert!(mail.unread && !mail.flagged);
        assert_eq!(state.counts(Folder::Inbox).unread, 4);
        assert_eq!(
            state.take_writes(),
            [Write::Star(MailId(1), false), Write::MarkUnread(MailId(1))]
        );
    }

    #[test]
    fn archive_needs_a_loaded_mail_outside_the_archive() {
        let mut state = MailboxState::new();
        assert!(state.archive_selected().is_none());

        let request = state.set_folder(Folder::Archive).unwrap();
        state.apply_load(
            &request,
            load_of(vec![summary(9, Folder::Archive, "Alt", false)], false),
        );
        assert!(state.archive_selected().is_none());

        // Sent mail stays where it is.
        let request = state.set_folder(Folder::Sent).unwrap();
        state.apply_load(
            &request,
            load_of(vec![summary(8, Folder::Sent, "Re: Alt", false)], false),
        );
        assert!(state.archive_selected().is_none());

        // A row whose summary has not arrived yet cannot be archived either.
        let request = state.set_folder(Folder::Inbox).unwrap();
        let load = Load {
            ids: vec![MailId(5)],
            summaries: Vec::new(),
            counts: None,
        };
        state.apply_load(&request, load);
        assert!(state.archive_selected().is_none());
        assert!(state.take_writes().is_empty());
    }

    #[test]
    fn superseded_loads_are_ignored() {
        let mut state = loaded();
        let old = state.set_query("rech").unwrap();
        let new = state.set_query("rechnung").unwrap();

        let stale = load_of(vec![summary(7, Folder::Inbox, "stale", false)], false);
        assert_eq!(state.apply_load(&old, stale), None);
        assert_eq!(state.len(), 4, "still the old rows");
        assert!(state.is_loading());

        let matches = inbox()
            .into_iter()
            .filter(|mail| mail.subject.starts_with("Rechnung"))
            .collect();
        state.apply_load(&new, load_of(matches, false));
        assert_eq!(state.len(), 2);
        assert_eq!(
            selected_id(&state),
            Some(2),
            "selection moves to the newest match"
        );
    }

    #[test]
    fn loads_that_raced_with_writes_are_requested_again() {
        let mut state = loaded();
        let request = state.set_query("rechnung").unwrap();
        state.select_next(); // marks mail 2 read while the load runs

        let matches = inbox()
            .into_iter()
            .filter(|mail| mail.subject.starts_with("Rechnung"))
            .collect();
        let again = state
            .apply_load(&request, load_of(matches, false))
            .expect("outdated: load again");
        assert_eq!(state.len(), 4, "nothing applied");
        assert_eq!(again.query, "rechnung");
        assert!(again.generation > request.generation);
        assert_eq!(again.keep, Some(MailId(2)));
    }

    #[test]
    fn cached_summaries_keep_local_changes() {
        let mut state = loaded();
        state.select_index(1); // mail 2 is read now
        state.take_writes();
        let request = state.set_query("rechnung").unwrap();
        // A copy fetched before the write reached the database still says unread.
        let mut fetched = inbox();
        fetched.retain(|mail| mail.subject.starts_with("Rechnung"));
        state.apply_load(&request, load_of(fetched, false));
        assert!(!state.selected_mail().unwrap().unread);
    }

    #[test]
    fn sync_refresh_replaces_only_changed_summaries() {
        let mut state = loaded();
        // Another client read mail 2; the sync engine reports it.
        state.invalidate(&[MailId(2)]);
        let request = state.refresh();
        assert!(request.counts);
        let mut rows = inbox();
        rows[1].unread = false;
        rows[2].subject = "never shown: the cached copy stays".into();
        state.apply_load(&request, load_of(rows, true));

        assert!(!state.mail_at(1).unwrap().unread);
        assert_eq!(state.mail_at(2).unwrap().subject, "Mittagessen");
        assert_eq!(state.counts(Folder::Inbox).unread, 3);
    }

    #[test]
    fn rows_without_summary_are_fetched_once_and_read_on_arrival() {
        let mut state = MailboxState::new();
        let request = state.reload();
        let rows: Vec<MailSummary> = (1..=500)
            .map(|id| summary(id, Folder::Inbox, "Mail", true))
            .collect();
        let load = Load {
            ids: rows.iter().map(|row| row.id).collect(),
            summaries: first_page(&rows.iter().map(|row| row.id).collect::<Vec<_>>(), None)
                .iter()
                .map(|id| rows[id.0 as usize - 1].clone())
                .collect(),
            counts: Some(counts_of(&rows)),
        };
        state.apply_load(&request, load);
        assert!(state.mail_at(MARGIN_AFTER - 1).is_some());
        assert!(state.mail_at(MARGIN_AFTER).is_none());

        // Jump to the end: the selection waits for its summary.
        state.select_last();
        assert!(state.selected_mail().is_none());
        assert!(state.take_writes().is_empty());
        let wanted = state.summaries_to_fetch(470..500);
        assert_eq!(wanted.len(), 30 + MARGIN_BEFORE);
        assert!(
            state.summaries_to_fetch(470..500).is_empty(),
            "already requested"
        );

        let fetched = wanted
            .iter()
            .map(|id| rows[id.0 as usize - 1].clone())
            .collect();
        state.insert_summaries(&wanted, fetched);
        assert_eq!(selected_id(&state), Some(500));
        assert!(!state.selected_mail().unwrap().unread);
        assert_eq!(state.take_writes(), [Write::MarkRead(MailId(500))]);
        assert_eq!(state.counts(Folder::Inbox).unread, 499);
    }

    #[test]
    fn first_page_surrounds_the_kept_mail() {
        let ids: Vec<MailId> = (0..1000).map(MailId).collect();
        assert_eq!(first_page(&ids, None), &ids[..MARGIN_AFTER]);
        let page = first_page(&ids, Some(MailId(500)));
        assert_eq!(page.first(), Some(&MailId(500 - MARGIN_BEFORE as i64)));
        assert_eq!(page.last(), Some(&MailId(500 + MARGIN_AFTER as i64 - 1)));
        assert!(first_page(&[], Some(MailId(1))).is_empty());
    }

    #[test]
    fn selection_survives_a_reload() {
        let mut state = loaded();
        state.select_index(2); // the write happens before the request: no race
        let request = state.reload();
        assert_eq!(state.apply_load(&request, load_of(inbox(), true)), None);
        assert_eq!(selected_id(&state), Some(3));
    }

    #[test]
    fn bodies_are_fetched_around_the_selection_once() {
        let mut state = loaded();
        assert_eq!(state.bodies_to_fetch(), [MailId(1), MailId(2), MailId(3)]);
        assert!(state.bodies_to_fetch().is_empty(), "already on their way");
        assert_eq!(state.selected_body(), None);

        state.insert_bodies(
            &[MailId(1), MailId(2), MailId(3)],
            vec![(MailId(1), Body::plain("Hallo"))],
        );
        let text = |state: &MailboxState| state.selected_body().map(|body| body.text.clone());
        assert_eq!(text(&state).as_deref(), Some("Hallo"));

        state.select_index(2);
        assert_eq!(state.bodies_to_fetch(), [MailId(4)]);
        assert_eq!(
            text(&state).as_deref(),
            Some(""),
            "missing mails get an empty body"
        );

        state.forget_bodies(&[MailId(4)]);
        assert_eq!(
            state.bodies_to_fetch(),
            [MailId(4)],
            "failed fetches are retried"
        );
    }
}
