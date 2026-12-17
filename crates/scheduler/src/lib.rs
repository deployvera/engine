//! Yerleştirme ve zamanlayıcı. Bugün yalnız yerleştirme kuralı var: host-api `pickServer()` ile
//! aynısı (en çok boş RAM, eşitlikte en az uygulama, tam eşitlikte listedeki ilk sunucu),
//! artı boşaltılan (drain) sunucuya hiç yerleştirme yapılmaması. Ayrıntı: `docs/mimari.md` §3.5.

/// Yerleştirme adayı bir sunucu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub free_ram_mb: u64,
    pub apps: u32,
    pub draining: bool,
}

/// Yeni bir hizmet için sunucu seçer; uygun sunucu yoksa `None`.
pub fn pick_node(nodes: &[Node]) -> Option<&Node> {
    let candidates = nodes.iter().filter(|node| !node.draining);
    candidates.reduce(|best, node| if is_better(node, best) { node } else { best })
}

fn is_better(node: &Node, best: &Node) -> bool {
    node.free_ram_mb > best.free_ram_mb
        || (node.free_ram_mb == best.free_ram_mb && node.apps < best.apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, free_ram_mb: u64, apps: u32, draining: bool) -> Node {
        Node { id: id.into(), free_ram_mb, apps, draining }
    }

    fn picked(nodes: &[Node]) -> Option<&str> {
        pick_node(nodes).map(|node| node.id.as_str())
    }

    #[test]
    fn prefers_most_free_ram() {
        assert_eq!(picked(&[node("a", 4_000, 1, false), node("b", 9_000, 50, false)]), Some("b"));
    }

    #[test]
    fn breaks_ram_tie_with_fewer_apps_then_list_order() {
        assert_eq!(picked(&[node("a", 8_000, 9, false), node("b", 8_000, 3, false)]), Some("b"));
        assert_eq!(picked(&[node("a", 8_000, 3, false), node("b", 8_000, 3, false)]), Some("a"));
    }

    #[test]
    fn never_places_on_a_draining_node() {
        assert_eq!(picked(&[node("a", 20_000, 0, true), node("b", 1_000, 9, false)]), Some("b"));
        assert_eq!(picked(&[node("a", 20_000, 0, true)]), None);
    }
}
