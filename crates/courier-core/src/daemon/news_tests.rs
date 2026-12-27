use super::*;

fn config(root: &Path) -> CourierConfig {
    let mut text = format!("state_dir = \"{}/state\"\n", root.display());
    for (id, letters) in [("large", 5), ("small", 1), ("middle", 3)] {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        for n in 0..letters {
            fs::write(dir.join(format!("{n}.md")), "x").unwrap();
        }
        text += &format!(
            "[[targets]]\nid = \"{id}\"\ninbox_dir = \"{}\"\nsession_id = \"s-{id}\"\n[targets.adapter]\ntype = \"ndjson_exec\"\nprogram = \"/usr/bin/false\"\n",
            dir.display()
        );
    }
    let path = root.join("config.toml");
    fs::write(&path, text).unwrap();
    CourierConfig::load_from_path(&path).unwrap()
}

fn event(path: PathBuf) -> notify::Event {
    notify::Event::new(notify::EventKind::Any).add_path(path)
}

#[test]
fn a_letter_names_only_its_own_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let owners = inbox_owners(&config(&root));
    let mut news = News::default();
    news.note(&event(root.join("small/new.md")), &owners);
    assert!(news.all.is_none());
    assert!(news.due(Duration::from_secs(60)).is_empty()); // not before its time
    assert!(news.next(Duration::ZERO).is_some());
    assert_eq!(news.due(Duration::ZERO), ["small"]);
    assert!(news.due(Duration::ZERO).is_empty() && news.next(Duration::ZERO).is_none());
    // what belongs to nobody makes everything be looked at
    news.note(&event(root.join("smaller/new.md")), &owners);
    assert!(news.since.is_empty() && news.all.is_some());
}

#[test]
fn a_full_channel_makes_everything_be_looked_at() {
    let (tx, mut rx) = mpsc::channel(2);
    for _ in 0..2 {
        tx.try_send(event(PathBuf::from("/in/a.md"))).unwrap();
    }
    let mut news = News::default();
    news.collect(&mut rx, &[(PathBuf::from("/in"), "a".into())]);
    assert!(news.all.is_some() && news.since.contains_key("a") && rx.is_empty());
}

#[test]
fn the_smallest_inbox_goes_first() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir.path().canonicalize().unwrap());
    assert_eq!(smallest_first(&config), ["small", "middle", "large"]);
}
