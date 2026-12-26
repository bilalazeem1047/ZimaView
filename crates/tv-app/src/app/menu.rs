//! The menu of a photo or video (or a selection of them): the same rows
//! wherever one is shown, separators between the kinds. The Trash has its own.

use crate::popmenu::Row;
use crate::shortcuts::{Binds, Cmd};

pub(super) const WIDTH: f32 = 236.0;

/// What a menu row does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum MenuAct {
    Copy,
    Duplicate,
    EditPlace,
    EditDate,
    Lock,
    Unlock,
    Delete,
    SaveFrame,
    Loop,
    AddPeople,
    /// Whoever is in the item copied last, onto these.
    PastePeople,
    UseAsCover,
    NotThisPerson,
    MoveToSomeoneElse,
    /// Out of the Trash.
    Restore,
    /// From the Trash to the Recycle Bin (asks first).
    Recycle,
}

/// What the menu is for.
#[derive(Clone, Copy, Default)]
pub(super) struct For<'a> {
    /// The viewer's "...": the viewer's own keys can be shown.
    pub viewer: bool,
    /// The shortcuts, shown beside the rows if the user asked for that.
    pub binds: Option<&'a Binds>,
    /// The viewer's video, and whether it loops.
    pub video: Option<bool>,
    /// In the Locked Folder.
    pub locked: bool,
    /// On a person's page: whether just one item is selected.
    pub person: Option<bool>,
    /// None of the items has a location / a real date: the row says Add.
    pub no_place: bool,
    pub no_date: bool,
    /// The one item copied last, if anyone is in it: Paste People shows,
    /// except on that item itself.
    pub paste: Option<i64>,
}

impl<'a> For<'a> {
    /// These items' say in the labels (none: they stay "Edit").
    pub fn of<'b>(mut self, items: impl Iterator<Item = &'b tv_people::MediaRef>) -> Self {
        let (mut any, mut placed, mut dated, mut other) = (false, false, false, false);
        for m in items {
            any = true;
            placed |= m.placed;
            dated |= m.dated;
            other |= self.paste != Some(m.id);
        }
        self.no_place = any && !placed;
        self.no_date = any && !dated;
        if any && !other {
            self.paste = None;
        }
        self
    }
}

/// The rows, and beside each what it does (None: a separator, or the row
/// that opens out).
pub(super) fn rows<'a>(m: For<'a>) -> (Vec<Option<MenuAct>>, Vec<Row<'a>>) {
    use MenuAct::*;
    // `everywhere`: the key also works on a grid's selection
    let keys = |c: Cmd, everywhere: bool| -> &'a str {
        match m.binds {
            Some(b) if b.in_menus && (m.viewer || everywhere) => b.hint(c),
            _ => "",
        }
    };
    let item = |icon: &'static str, label: &'static str, keys: &'a str| Row::Item { icon: Some(icon), label, keys, danger: false, switch: None, checked: false, disabled: false };
    let mut v: Vec<(Option<MenuAct>, Row<'a>)> = vec![
        (Some(Copy), item("\u{E8C8}", "Copy", keys(Cmd::Copy, false))),
        (Some(Duplicate), item("\u{F413}", "Duplicate", keys(Cmd::Duplicate, false))),
        (None, Row::Expand { icon: "\u{E70F}", label: "Edit Metadata" }),
        (Some(EditPlace), Row::Child { icon: "\u{E707}", label: if m.no_place { "Add Location" } else { "Edit Location" } }),
        (Some(EditDate), Row::Child { icon: "\u{E787}", label: if m.no_date { "Add Date & Time" } else { "Edit Date & Time" } }),
        if m.locked { (Some(Unlock), item("\u{E785}", "Unlock", keys(Cmd::Lock, false))) } else { (Some(Lock), item("\u{E72E}", "Lock", keys(Cmd::Lock, true))) },
        (Some(Delete), Row::Delete { icon: "\u{E74D}", label: "Delete", keys: keys(Cmd::Delete, true) }),
    ];
    if let Some(looping) = m.video {
        v.push((None, Row::Sep));
        v.push((Some(SaveFrame), item("\u{E722}", "Save Frame as Photo", "")));
        v.push((Some(Loop), Row::Item { icon: Some("\u{E8EE}"), label: "Loop", keys: keys(Cmd::Loop, false), danger: false, switch: Some(looping), checked: false, disabled: false }));
    }
    v.push((None, Row::Sep));
    v.push((Some(AddPeople), item("\u{E8FA}", "Add People", "")));
    if m.paste.is_some() {
        v.push((Some(PastePeople), item("\u{E77F}", "Paste People", "")));
    }
    if let Some(one) = m.person {
        v.push((Some(UseAsCover), Row::Item { icon: Some("\u{E91B}"), label: "Use as Cover", keys: "", danger: false, switch: None, checked: false, disabled: !one }));
        v.push((Some(NotThisPerson), item("\u{E8F8}", "Not This Person", "")));
        v.push((Some(MoveToSomeoneElse), item("\u{E8AB}", "Move to Someone Else", "")));
    }
    v.into_iter().unzip()
}

/// The Trash's selection menu.
pub(super) fn trash_rows() -> (Vec<Option<MenuAct>>, Vec<Row<'static>>) {
    let row = |icon: &'static str, label: &'static str, danger: bool| Row::Item { icon: Some(icon), label, keys: "", danger, switch: None, checked: false, disabled: false };
    vec![(Some(MenuAct::Restore), row("\u{E777}", "Restore", false)), (Some(MenuAct::Recycle), row("\u{E74D}", "Move to Recycle Bin", true))].into_iter().unzip()
}
