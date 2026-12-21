//! Where saved connections sit in the navigator: top-level connections and
//! folders in the order the user arranged them, each folder holding its
//! connections in order. Folders do not nest.
//!
//! Every change returns whether it changed anything, so callers only save
//! and redraw when something moved.

use crate::{ConnectionId, FolderId};

/// A named folder of connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionFolder {
    pub id: FolderId,
    pub name: String,
    /// Its connections, in order.
    pub connections: Vec<ConnectionId>,
}

/// One thing at the top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Connection(ConnectionId),
    Folder(ConnectionFolder),
}

/// Something that can be moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Item {
    Connection(ConnectionId),
    Folder(FolderId),
}

/// Where a moved item goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Next to an item, in whatever holds it.
    Before(Item),
    After(Item),
    /// At the end of a folder. Connections only.
    Into(FolderId),
    /// At the end of the top level.
    End,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub entries: Vec<Entry>,
}

impl Layout {
    /// The folders, in order.
    pub fn folders(&self) -> impl Iterator<Item = &ConnectionFolder> {
        self.entries.iter().filter_map(|entry| match entry {
            Entry::Folder(folder) => Some(folder),
            Entry::Connection(_) => None,
        })
    }

    pub fn folder(&self, id: FolderId) -> Option<&ConnectionFolder> {
        self.folders().find(|folder| folder.id == id)
    }

    fn folder_mut(&mut self, id: FolderId) -> Option<&mut ConnectionFolder> {
        self.entries.iter_mut().find_map(|entry| match entry {
            Entry::Folder(folder) if folder.id == id => Some(folder),
            _ => None,
        })
    }

    /// The folder a connection is in; `None` at the top level or when it is
    /// not in the layout.
    pub fn folder_of(&self, id: ConnectionId) -> Option<FolderId> {
        self.folders()
            .find(|folder| folder.connections.contains(&id))
            .map(|folder| folder.id)
    }

    /// Every connection, top to bottom.
    pub fn order(&self) -> Vec<ConnectionId> {
        let mut out = Vec::new();
        for entry in &self.entries {
            match entry {
                Entry::Connection(id) => out.push(*id),
                Entry::Folder(folder) => out.extend(&folder.connections),
            }
        }
        out
    }

    fn contains(&self, item: Item) -> bool {
        match item {
            Item::Connection(id) => self.order().contains(&id),
            Item::Folder(id) => self.folder(id).is_some(),
        }
    }

    /// Hold exactly `ids`: forget connections not among them and add the
    /// missing ones at the end of the top level.
    pub fn sync(&mut self, ids: &[ConnectionId]) -> bool {
        let before = self.clone();
        for id in self.order() {
            if !ids.contains(&id) {
                self.remove(id);
            }
        }
        let known = self.order();
        for id in ids {
            if !known.contains(id) {
                self.entries.push(Entry::Connection(*id));
            }
        }
        *self != before
    }

    /// Put a connection at the end of `folder` (the top level for `None`),
    /// adding it if it is new. One already there stays where it is, as does
    /// one asked into a folder that does not exist.
    pub fn place(&mut self, id: ConnectionId, folder: Option<FolderId>) -> bool {
        let known = self.order().contains(&id);
        if known && self.folder_of(id) == folder {
            return false;
        }
        match folder {
            Some(folder) if self.folder(folder).is_none() => {
                if known {
                    return false;
                }
                self.entries.push(Entry::Connection(id));
            }
            Some(folder) => {
                self.remove(id);
                if let Some(folder) = self.folder_mut(folder) {
                    folder.connections.push(id);
                }
            }
            None => {
                self.remove(id);
                self.entries.push(Entry::Connection(id));
            }
        }
        true
    }

    pub fn remove(&mut self, id: ConnectionId) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| *entry != Entry::Connection(id));
        let mut removed = self.entries.len() != before;
        for entry in &mut self.entries {
            if let Entry::Folder(folder) = entry {
                let count = folder.connections.len();
                folder.connections.retain(|member| *member != id);
                removed |= folder.connections.len() != count;
            }
        }
        removed
    }

    /// Add an empty folder at the end of the top level.
    pub fn add_folder(&mut self, name: String) -> FolderId {
        let id = FolderId::new();
        self.entries.push(Entry::Folder(ConnectionFolder {
            id,
            name,
            connections: Vec::new(),
        }));
        id
    }

    pub fn rename_folder(&mut self, id: FolderId, name: String) -> bool {
        match self.folder_mut(id) {
            Some(folder) if folder.name != name => {
                folder.name = name;
                true
            }
            _ => false,
        }
    }

    /// Remove a folder; its connections take its place at the top level.
    pub fn delete_folder(&mut self, id: FolderId) -> bool {
        let Some(index) = self.root_index(Item::Folder(id)) else {
            return false;
        };
        let Entry::Folder(folder) = self.entries.remove(index) else {
            unreachable!("root_index found a folder");
        };
        let members = folder.connections.into_iter().map(Entry::Connection);
        self.entries.splice(index..index, members);
        true
    }

    /// Where an item sits at the top level, if it does.
    fn root_index(&self, item: Item) -> Option<usize> {
        self.entries.iter().position(|entry| match (entry, item) {
            (Entry::Connection(id), Item::Connection(wanted)) => *id == wanted,
            (Entry::Folder(folder), Item::Folder(wanted)) => folder.id == wanted,
            _ => false,
        })
    }

    /// Whether `item` may go to `target`. A folder only moves among the top
    /// level: never into a folder or next to a connection in one.
    pub fn can_move(&self, item: Item, target: Target) -> bool {
        if !self.contains(item) {
            return false;
        }
        match target {
            Target::End => true,
            Target::Into(folder) => {
                matches!(item, Item::Connection(_)) && self.folder(folder).is_some()
            }
            Target::Before(other) | Target::After(other) => {
                if other == item || !self.contains(other) {
                    return false;
                }
                match (item, other) {
                    (Item::Folder(_), Item::Connection(id)) => self.folder_of(id).is_none(),
                    _ => true,
                }
            }
        }
    }

    /// Move `item` to `target`, if [`Self::can_move`] allows it.
    pub fn move_item(&mut self, item: Item, target: Target) -> bool {
        if !self.can_move(item, target) {
            return false;
        }
        let before = self.clone();
        let entry = match item {
            Item::Connection(id) => {
                self.remove(id);
                Entry::Connection(id)
            }
            Item::Folder(id) => {
                let index = self.root_index(item).expect("can_move checked it exists");
                let entry = self.entries.remove(index);
                debug_assert!(matches!(&entry, Entry::Folder(folder) if folder.id == id));
                entry
            }
        };
        let (other, after) = match target {
            Target::End => {
                self.entries.push(entry);
                return *self != before;
            }
            Target::Into(folder) => {
                let Entry::Connection(id) = entry else {
                    unreachable!("can_move keeps folders out of folders");
                };
                if let Some(folder) = self.folder_mut(folder) {
                    folder.connections.push(id);
                }
                return *self != before;
            }
            Target::Before(other) => (other, false),
            Target::After(other) => (other, true),
        };
        if let Some(index) = self.root_index(other) {
            self.entries.insert(index + after as usize, entry);
        } else if let (Item::Connection(other), Entry::Connection(id)) = (other, entry)
            && let Some(folder) = self.folder_of(other).and_then(|f| self.folder_mut(f))
        {
            let index = folder.connections.iter().position(|c| *c == other);
            let index = index.expect("folder_of found it") + after as usize;
            folder.connections.insert(index, id);
        }
        *self != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids<const N: usize>() -> [ConnectionId; N] {
        std::array::from_fn(|_| ConnectionId::new())
    }

    fn folder(layout: &mut Layout, name: &str, members: &[ConnectionId]) -> FolderId {
        let id = layout.add_folder(name.into());
        for member in members {
            layout.place(*member, Some(id));
        }
        id
    }

    #[test]
    fn sync_adds_new_connections_at_the_end_and_forgets_deleted_ones() {
        let [a, b, c] = ids();
        let mut layout = Layout::default();
        assert!(layout.sync(&[a, b]));
        let f = folder(&mut layout, "f", &[b]);
        assert!(layout.sync(&[b, c]));
        assert_eq!(layout.order(), [b, c]);
        assert_eq!(layout.folder(f).unwrap().connections, [b]);
        assert!(!layout.sync(&[b, c]));
    }

    #[test]
    fn placing_moves_to_the_end_of_a_folder_unless_already_in_it() {
        let [a, b, c] = ids();
        let mut layout = Layout::default();
        layout.sync(&[a, b, c]);
        let f = folder(&mut layout, "f", &[c, a]);
        assert_eq!(layout.order(), [b, c, a]);
        assert!(!layout.place(c, Some(f)), "already there: stays first");
        assert!(layout.place(c, None));
        assert_eq!(layout.order(), [b, a, c]);
        assert_eq!(layout.folder_of(a), Some(f));
        assert_eq!(layout.folder_of(c), None);
        assert!(!layout.place(b, Some(FolderId::new())), "no such folder");
        let new = ConnectionId::new();
        assert!(layout.place(new, Some(f)));
        assert_eq!(layout.folder(f).unwrap().connections, [a, new]);
    }

    #[test]
    fn deleting_a_folder_leaves_its_connections_in_its_place() {
        let [a, b, c, d] = ids();
        let mut layout = Layout::default();
        layout.sync(&[a]);
        let f = folder(&mut layout, "f", &[b, c]);
        layout.place(d, None);
        assert!(layout.delete_folder(f));
        assert_eq!(layout.entries, [a, b, c, d].map(Entry::Connection).to_vec());
        assert!(!layout.delete_folder(f));
    }

    #[test]
    fn connections_move_anywhere() {
        let [a, b, c, d] = ids();
        let mut layout = Layout::default();
        layout.sync(&[a, b]);
        let f = folder(&mut layout, "f", &[c, d]);
        let conn = Item::Connection;

        // Into a folder, next to a member.
        assert!(layout.move_item(conn(a), Target::After(conn(c))));
        assert_eq!(layout.folder(f).unwrap().connections, [c, a, d]);
        // Out again, before the folder.
        assert!(layout.move_item(conn(d), Target::Before(Item::Folder(f))));
        assert_eq!(layout.order(), [b, d, c, a]);
        // To the end of a folder, and of the top level.
        assert!(layout.move_item(conn(b), Target::Into(f)));
        assert_eq!(layout.folder(f).unwrap().connections, [c, a, b]);
        assert!(layout.move_item(conn(c), Target::End));
        assert_eq!(layout.order(), [d, a, b, c]);
        // Onto itself, or where it already is: nothing changes.
        assert!(!layout.move_item(conn(c), Target::After(conn(c))));
        assert!(!layout.move_item(conn(c), Target::End));
    }

    #[test]
    fn folders_stay_at_the_top_level() {
        let [a, b] = ids();
        let mut layout = Layout::default();
        layout.sync(&[a]);
        let f = folder(&mut layout, "f", &[b]);
        let g = folder(&mut layout, "g", &[]);
        let (f_item, g_item) = (Item::Folder(f), Item::Folder(g));

        assert!(!layout.can_move(g_item, Target::Into(f)));
        assert!(!layout.can_move(g_item, Target::After(Item::Connection(b))));
        assert!(!layout.move_item(g_item, Target::Before(Item::Connection(b))));
        assert!(layout.move_item(g_item, Target::Before(Item::Connection(a))));
        assert!(layout.move_item(f_item, Target::Before(g_item)));
        let names: Vec<_> = layout.folders().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["f", "g"]);
        assert_eq!(layout.order(), [b, a]);
    }

    #[test]
    fn renaming_reports_a_change_only_for_a_new_name() {
        let mut layout = Layout::default();
        let f = layout.add_folder("f".into());
        assert!(!layout.rename_folder(f, "f".into()));
        assert!(layout.rename_folder(f, "prod".into()));
        assert_eq!(layout.folder(f).unwrap().name, "prod");
        assert!(!layout.rename_folder(FolderId::new(), "x".into()));
    }
}
