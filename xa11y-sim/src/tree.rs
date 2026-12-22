//! Synthetic accessibility trees. Node ids are document order, so an id is
//! also a rank. Every node has a real `ElementData`, which is what lets the
//! production matcher decide membership.

use serde::Deserialize;
use xa11y_core::{ElementData, Role};

pub struct Node {
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Children a macOS container lists again although a row owns them
    /// (Chromium's `AXColumn`). Read and then discarded.
    pub repeats: Vec<usize>,
    /// Not showing, so a Linux snapshot climbs its ancestors to say why.
    pub hidden: bool,
    pub data: ElementData,
}

pub struct SimTree {
    pub label: String,
    pub nodes: Vec<Node>,
}

/// Appends nodes in document order.
struct Builder(Vec<Node>);

impl Builder {
    fn add(&mut self, parent: Option<usize>, role: Role, name: Option<String>) -> usize {
        let id = self.0.len();
        let mut data = ElementData::for_role(role);
        data.handle = id as u64 + 1;
        data.states.enabled = true;
        if role == Role::StaticText {
            data.value.clone_from(&name);
        }
        data.name = name;
        self.0.push(Node {
            parent,
            children: Vec::new(),
            repeats: Vec::new(),
            hidden: false,
            data,
        });
        if let Some(parent) = parent {
            self.0[parent].children.push(id);
        }
        id
    }
    fn chain(&mut self, mut parent: usize, role: Role, depth: usize) -> usize {
        for _ in 0..depth {
            parent = self.add(Some(parent), role, None);
        }
        parent
    }
    fn finish(self, label: impl Into<String>) -> SimTree {
        SimTree {
            label: label.into(),
            nodes: self.0,
        }
    }
}

/// Which bridge's view of the page to build.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flavor {
    Linux,
    MacOS,
    Windows,
}

impl SimTree {
    /// `test-apps/electron/large-tree.html` as Chromium exposes it. Role
    /// counts and depth match what the desktop performance job records.
    pub fn library(flavor: Flavor) -> Self {
        let mac = flavor == Flavor::MacOS;
        let mut b = Builder(Vec::new());
        let app = b.add(None, Role::Application, Some("Electron".into()));
        let window = b.add(Some(app), Role::Window, Some("Large library".into()));
        if mac {
            b.add(Some(window), Role::Group, None);
        } else {
            let bar = b.add(Some(window), Role::Group, None);
            b.add(Some(bar), Role::MenuBar, None);
            let frame = b.add(Some(bar), Role::Group, None);
            for name in ["Minimize", "Maximize", "Close", "Menu"] {
                b.add(Some(frame), Role::Button, Some(name.into()));
            }
        }
        let outer = b.chain(window, Role::Group, if mac { 7 } else { 6 });
        let web = b.add(Some(outer), Role::WebArea, Some("Large library".into()));
        let body = b.add(Some(web), Role::Group, None);
        b.add(Some(body), Role::Button, Some("OK".into()));
        let main = b.add(Some(body), Role::Landmark, None);
        let mut hidden = Vec::new();
        for i in 0..595 {
            let first = b.0.len();
            let mut parent = b.add(Some(main), Role::Group, Some(format!("Album {i}")));
            parent = b.chain(parent, Role::Group, if i == 0 { 23 } else { 2 });
            b.add(Some(parent), Role::Button, Some(format!("Play track {i}")));
            b.add(Some(parent), Role::StaticText, Some(format!("T{i}")));
            if i < 378 {
                let link = b.add(Some(parent), Role::Link, Some(format!("A{i}")));
                b.add(Some(link), Role::StaticText, Some(format!("A{i}")));
            }
            if i >= 450 {
                hidden.extend(first..b.0.len());
            }
        }
        let first = b.0.len();
        let table = b.add(Some(body), Role::Table, Some("Queue".into()));
        let mut columns = [Vec::new(), Vec::new()];
        for i in 0..128 {
            let row = b.add(Some(table), Role::TableRow, None);
            let title = b.add(Some(row), Role::TableCell, None);
            b.add(Some(title), Role::StaticText, Some(format!("Title {i}")));
            let artist = if i < 62 {
                let cell = b.add(Some(row), Role::TableCell, None);
                b.add(Some(cell), Role::StaticText, Some(format!("Artist {i}")));
                cell
            } else {
                b.add(Some(row), Role::TableCell, Some(format!("Artist {i}")))
            };
            columns[0].push(title);
            columns[1].push(artist);
        }
        hidden.extend(first..b.0.len());
        if mac {
            for cells in columns {
                let column = b.add(Some(table), Role::Group, None);
                b.0[column].repeats = cells;
            }
        }
        b.add(Some(body), Role::Button, Some("End of library".into()));
        for id in hidden {
            b.0[id].hidden = true;
        }
        b.finish("library")
    }

    /// A 113-node desktop form with 16 buttons, sized like the stock Qt app.
    pub fn form() -> Self {
        let mut b = Builder(Vec::new());
        let app = b.add(None, Role::Application, Some("Form".into()));
        let window = b.add(Some(app), Role::Window, Some("Form".into()));
        for name in ["OK", "Cancel", "Open Dialog"] {
            b.add(Some(window), Role::Button, Some(name.into()));
        }
        for g in 0..12 {
            let group = b.add(Some(window), Role::Group, Some(format!("Section {g}")));
            for i in 0..4 {
                b.add(
                    Some(group),
                    Role::StaticText,
                    Some(format!("Label {g}.{i}")),
                );
            }
            b.add(Some(group), Role::TextField, Some(format!("Field {g}")));
            b.add(Some(group), Role::CheckBox, Some(format!("Option {g}")));
            b.add(Some(group), Role::Button, Some(format!("Apply {g}")));
        }
        b.add(Some(window), Role::Slider, Some("Volume".into()));
        for i in 0..10 {
            b.add(Some(window), Role::StaticText, Some(format!("Status {i}")));
        }
        b.add(Some(window), Role::Button, Some("Close".into()));
        b.finish("form")
    }

    /// One container with `n` buttons: a long list or virtualized grid.
    pub fn wide(n: usize) -> Self {
        let mut b = Builder(Vec::new());
        let app = b.add(None, Role::Application, Some("Wide".into()));
        let window = b.add(Some(app), Role::Window, Some("Wide".into()));
        let list = b.add(Some(window), Role::List, Some("Items".into()));
        for i in 0..n {
            b.add(Some(list), Role::Button, Some(format!("Item {i}")));
        }
        b.finish(format!("wide:{n}"))
    }

    /// Nested groups with a button at each level, `depth` levels.
    pub fn deep(depth: usize) -> Self {
        let mut b = Builder(Vec::new());
        let app = b.add(None, Role::Application, Some("Deep".into()));
        let mut parent = b.add(Some(app), Role::Window, Some("Deep".into()));
        for i in 0..depth {
            parent = b.add(Some(parent), Role::Group, Some(format!("Level {i}")));
            b.add(Some(parent), Role::Button, Some(format!("Button {i}")));
        }
        b.finish(format!("deep:{depth}"))
    }

    /// `n` nodes with a fixed fan-out. One leaf in `sparsity` is a button.
    pub fn uniform(n: usize, fanout: usize, sparsity: usize) -> Self {
        fn grow(b: &mut Builder, parent: usize, n: usize, fanout: usize, sparsity: usize) {
            let mut left = n;
            for k in 0..fanout {
                let share = left.div_ceil(fanout - k);
                if share == 0 {
                    return;
                }
                left -= share;
                let id = b.0.len();
                if share == 1 {
                    let (role, word) = if id.is_multiple_of(sparsity) {
                        (Role::Button, "Button")
                    } else {
                        (Role::StaticText, "Text")
                    };
                    b.add(Some(parent), role, Some(format!("{word} {id}")));
                } else {
                    let group = b.add(Some(parent), Role::Group, Some(format!("Group {id}")));
                    grow(b, group, share - 1, fanout, sparsity);
                }
            }
        }
        let mut b = Builder(Vec::new());
        let app = b.add(None, Role::Application, Some("Uniform".into()));
        let window = b.add(Some(app), Role::Window, Some("Uniform".into()));
        grow(
            &mut b,
            window,
            n.saturating_sub(2),
            fanout.max(2),
            sparsity.max(1),
        );
        b.finish(format!("uniform:{n},{fanout},{sparsity}"))
    }

    /// The nested `{role, name, value, children}` shape `tree()` returns in
    /// every binding.
    pub fn from_json(label: &str, text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Dump {
            role: String,
            name: Option<String>,
            value: Option<String>,
            #[serde(default)]
            children: Vec<Dump>,
        }
        fn add(b: &mut Builder, parent: Option<usize>, dump: Dump) -> Result<(), String> {
            let role = Role::from_snake_case(&dump.role)
                .ok_or_else(|| format!("unknown role {:?}", dump.role))?;
            let id = b.add(parent, role, dump.name);
            b.0[id].data.value = dump.value;
            dump.children
                .into_iter()
                .try_for_each(|child| add(b, Some(id), child))
        }
        let dump = serde_json::from_str(text).map_err(|e| format!("{label}: {e}"))?;
        let mut b = Builder(Vec::new());
        add(&mut b, None, dump).map_err(|e| format!("{label}: {e}"))?;
        Ok(b.finish(label))
    }

    /// `library`, `form`, `wide:N`, `deep:N`, `uniform:N,FANOUT,SPARSITY`,
    /// or a path to a JSON dump.
    pub fn parse(spec: &str, flavor: Flavor) -> Result<Self, String> {
        let (kind, args) = spec.split_once(':').unwrap_or((spec, ""));
        let numbers = || {
            args.split(',')
                .map(|n| n.parse::<usize>().map_err(|e| format!("{spec}: {e}")))
                .collect::<Result<Vec<_>, _>>()
        };
        match kind {
            "library" => Ok(Self::library(flavor)),
            "form" => Ok(Self::form()),
            "wide" | "deep" | "uniform" => match (kind, numbers()?.as_slice()) {
                ("wide", [n]) => Ok(Self::wide(*n)),
                ("deep", [n]) => Ok(Self::deep(*n)),
                ("uniform", [n, f, s]) => Ok(Self::uniform(*n, *f, *s)),
                _ => Err(format!("{spec}: wrong number of arguments")),
            },
            _ => {
                let text = std::fs::read_to_string(spec).map_err(|e| {
                    format!("{spec} is neither a built-in tree nor a readable file: {e}")
                })?;
                Self::from_json(spec, &text)
            }
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
    pub fn role(&self, id: usize) -> Role {
        self.nodes[id].data.role
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn roles(tree: &SimTree) -> BTreeMap<&'static str, usize> {
        let mut roles = BTreeMap::new();
        for node in &tree.nodes {
            *roles.entry(node.data.role.to_snake_case()).or_default() += 1;
        }
        roles
    }

    /// Role histograms from the desktop performance artifacts.
    #[test]
    fn library_matches_the_recorded_role_mix() {
        let linux = SimTree::library(Flavor::Linux);
        assert_eq!(linux.len(), 4347);
        let mac = SimTree::library(Flavor::MacOS);
        assert_eq!(mac.len(), 4344);
        for (tree, groups, buttons) in [(&linux, 1815, 601), (&mac, 1817, 597)] {
            let roles = roles(tree);
            for (role, n) in [
                ("group", groups),
                ("button", buttons),
                ("static_text", 1163),
                ("link", 378),
                ("table_row", 128),
                ("table_cell", 256),
            ] {
                assert_eq!(roles[role], n, "{role}");
            }
        }
    }

    #[test]
    fn ids_are_document_order_and_sizes_are_as_asked() {
        let tree = SimTree::uniform(5000, 6, 4);
        assert_eq!(tree.len(), 5000);
        let mut order = Vec::new();
        let mut stack = vec![0];
        while let Some(id) = stack.pop() {
            order.push(id);
            stack.extend(tree.nodes[id].children.iter().rev());
        }
        assert!(order.into_iter().eq(0..5000));
    }

    #[test]
    fn json_dumps_load() {
        let tree = SimTree::from_json(
            "t",
            r#"{"role":"application","name":"A","value":null,
                "children":[{"role":"button","name":"OK","value":null,"children":[]}]}"#,
        )
        .unwrap();
        assert_eq!((tree.len(), tree.role(1)), (2, Role::Button));
        assert!(SimTree::from_json("t", r#"{"role":"nope"}"#).is_err());
    }
}
