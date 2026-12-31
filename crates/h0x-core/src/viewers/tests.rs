use super::*;
use crate::wire;
use std::cell::Cell;

thread_local! {
    pub(super) static PAINTS: Cell<usize> = const { Cell::new(0) };
}

#[test]
fn resize_drags_serialize_nothing_without_observers_and_only_latest_when_stalled() {
    let root = crate::platform::test_scratch().join(format!("h0x-core-resize-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let id = {
        let mut st = core.lock();
        let id = st
            .reg
            .create(
                crate::terminals::NewTerminal { argv: vec!["sh".into()], cols: 80, rows: 24, ..Default::default() },
                0,
            )
            .unwrap();
        st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 20));
        id
    };
    let leader = Arc::new(Conn::default());
    let request = |observe, resize_notifications| AttachRequest {
        observe,
        resize_notifications,
        history: 0,
        size: (80, 24),
        display: Display::default(),
        resumed: false,
        caller: None,
    };
    let channel = core.attach(&leader, id, request(false, false)).unwrap();
    PAINTS.set(0);
    for cols in 81..100 {
        core.viewer_resize(&leader, channel, cols, 24);
    }
    assert_eq!(PAINTS.get(), 0, "desktop-only drags must not serialize paints");
    let observer = Arc::new(Conn::default());
    let observed = core.attach(&observer, id, request(true, true)).unwrap();
    observer.with(|out| {
        out.resume(observed);
        out.data(observed, &vec![b'x'; wire::WINDOW]);
        while out.next_frame().is_some() {}
    });
    PAINTS.set(0);
    for cols in 100..200 {
        core.viewer_resize(&leader, channel, cols, 24);
        core.prepare_repaints(&observer);
    }
    assert_eq!(PAINTS.get(), 0, "no serialization while credit stalled");
    observer.with(|out| {
        assert_eq!(out.queued(observed), 0, "no obsolete paints accumulated");
        assert!(out.next_frame().is_none());
        out.credit(observed, wire::WINDOW);
    });
    core.prepare_repaints(&observer);
    assert_eq!(PAINTS.get(), 1);
    observer.with(|out| {
        let frame = out.next_frame().unwrap();
        assert_eq!(frame[4], wire::RESIZE);
        assert_eq!(&frame[wire::HEADER..], &[199, 0, 24, 0]);
        let frame = out.next_frame().unwrap();
        assert_eq!(frame[4], wire::DATA);
        assert_eq!(frame[wire::HEADER], 0x18, "cancel a partial old-grid sequence");
    });
    core.prepare_repaints(&observer);
    assert_eq!(PAINTS.get(), 1, "unchanged grid is not repainted twice");
    // Exit before the writer next wakes must still deliver the final screen.
    core.viewer_resize(&leader, channel, 200, 24);
    core.record_finish(&mut core.lock(), id, proto::Exit { code: Some(0), signal: None }, "exited");
    observer.with(|out| {
        let size = out.next_frame().expect("final resize");
        assert_eq!(size[4], wire::RESIZE);
        assert_eq!(&size[wire::HEADER..], &[200, 0, 24, 0]);
        assert_eq!(out.next_frame().unwrap()[4], wire::DATA);
        while let Some(frame) = out.next_frame() {
            if frame[4] == wire::CLOSE {
                break;
            }
        }
    });
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

/// A core with one terminal of 200 x 24 on a fake holder, whose frames are returned.
fn core_with_screen(history_bytes: usize) -> (Arc<Core>, u32, std::sync::mpsc::Receiver<Vec<u8>>, std::path::PathBuf) {
    let root = crate::platform::test_scratch().join(format!("h0x-core-viewers-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], cols: 200, rows: 24, ..Default::default() };
    let (link, frames) = crate::runtime::Link::fake("fake");
    let mut st = core.lock();
    let id = st.reg.create(new, 0).unwrap();
    st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
    st.screens.insert(id, ghostty_vt::Terminal::new(200, 24, history_bytes));
    st.holders.push(link);
    drop(st);
    (core, id, frames, root)
}

fn person(history: usize, size: (u16, u16)) -> AttachRequest {
    AttachRequest {
        observe: false,
        resize_notifications: false,
        history,
        size,
        display: Display::default(),
        resumed: false,
        caller: None,
    }
}

const LINES: usize = 30_000;

fn numbered(lines: std::ops::Range<usize>) -> Vec<u8> {
    lines.map(|n| format!("line {n:05} {}\r\n", "x".repeat(170))).collect::<String>().into_bytes()
}

/// The numbers of the lines in what a viewer that reads everything is sent.
fn lines_read(conn: &Conn, channel: u32) -> Vec<usize> {
    let mut bytes = Vec::new();
    conn.with(|out| {
        out.resume(channel);
        while let Some(frame) = out.next_frame() {
            out.credit(channel, frame.len());
            bytes.extend_from_slice(&frame[wire::HEADER..]);
        }
    });
    let text = String::from_utf8_lossy(&bytes);
    text.split("line ").skip(1).map(|rest| rest[..5].parse().unwrap()).collect()
}

#[test]
fn a_first_picture_past_every_limit_arrives_whole_and_once() {
    let (core, id, _frames, root) = core_with_screen(256 << 20);
    core.output(&mut core.lock(), id, &numbered(0..LINES));
    let viewer = Arc::new(Conn::default());
    let channel = core.attach(&viewer, id, person(LINES, (200, 24))).unwrap();
    assert!(viewer.outbox().queued(channel) > wire::MAX_PENDING);
    assert!(lines_read(&viewer, channel).into_iter().eq(0..LINES));
    core.output(&mut core.lock(), id, &numbered(LINES..LINES + 3));
    assert!(lines_read(&viewer, channel).into_iter().eq(LINES..LINES + 3), "then only what is new");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn lines_printed_while_a_big_first_picture_is_on_its_way_follow_it() {
    let (core, id, _frames, root) = core_with_screen(256 << 20);
    core.output(&mut core.lock(), id, &numbered(0..LINES));
    let viewer = Arc::new(Conn::default());
    let channel = core.attach(&viewer, id, person(LINES, (200, 24))).unwrap();
    core.output(&mut core.lock(), id, &numbered(LINES..LINES + 3));
    let read = lines_read(&viewer, channel);
    let (first, count) = (read.first().copied(), read.len());
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
    assert!(read.into_iter().eq(0..LINES + 3), "{count} lines from {first:?}");
}

#[test]
fn a_size_too_small_to_draw_in_changes_nothing() {
    let (core, id, frames, root) = core_with_screen(1 << 20);
    let size = || {
        let st = core.lock();
        ((st.reg.terminals[&id].cols, st.reg.terminals[&id].rows), st.screens[&id].size())
    };
    let resizes = || frames.try_iter().filter(|f| f[0] == proto::RESIZE).count();
    let observer = Arc::new(Conn::default());
    let watch = AttachRequest { observe: true, resize_notifications: true, ..person(0, (200, 24)) };
    let observed = core.attach(&observer, id, watch).unwrap();
    let viewer = Arc::new(Conn::default());
    let channel = core.attach(&viewer, id, person(0, (1, 24))).unwrap(); // a pane that opens this narrow
    lines_read(&observer, observed);
    for (cols, rows) in [(1, 24), (0, 24), (1, 1), (200, 0), (0, 0), (1, u16::MAX)] {
        core.viewer_resize(&viewer, channel, cols, rows);
        assert_eq!(size(), ((200, 24), (200, 24)), "{cols}x{rows}");
    }
    core.prepare_repaints(&observer);
    assert_eq!(resizes(), 0, "the program hears of none");
    assert!(observer.outbox().next_frame().is_none(), "nor does an observer");
    core.viewer_resize(&viewer, channel, 2, 1);
    assert_eq!((size(), resizes()), (((2, 1), (2, 1)), 1), "the smallest that counts");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}
