//! Live screen tests. They need an interactive desktop; without one they print why and skip.

use std::time::Instant;
use win_colour_picker::{
    PickError, Point, cursor_position, magnifier_at, pick_under_cursor, pixel_at, virtual_screen,
};

fn skip(e: &PickError) {
    eprintln!("SKIPPED win-colour-picker screen test: {e} (no interactive desktop?)");
}

#[test]
fn virtual_screen_and_cursor_are_physical_pixels() {
    let screen = virtual_screen();
    assert!(screen.width > 0 && screen.height > 0, "{screen:?}");
    match cursor_position() {
        Ok(p) => {
            // The cursor is always on some monitor; in physical pixels it lies inside the
            // physical virtual screen (a logical-pixel position would not on scaled displays
            // near the right / bottom edges, and this is what we check against).
            assert!(screen.contains(p), "{p:?} outside {screen:?}");
        }
        Err(e) => skip(&e),
    }
}

#[test]
fn nine_by_nine_magnifier_matches_single_pixel_reads() {
    let screen = virtual_screen();
    let center = Point {
        x: screen.x + screen.width / 2,
        y: screen.y + screen.height / 2,
    };
    let t = Instant::now();
    let m = match magnifier_at(center, 4) {
        Ok(m) => m,
        Err(e) => return skip(&e),
    };
    let elapsed = t.elapsed();
    assert_eq!(m.side(), 9);
    assert_eq!(m.pixels.len(), 81);
    assert!(
        m.pixels.iter().all(Option::is_some),
        "centre block is on screen"
    );
    if let Some(dpi) = m.dpi {
        assert!((96..=96 * 5).contains(&dpi), "dpi {dpi}");
    }
    let t = Instant::now();
    for _ in 0..10 {
        let _ = magnifier_at(center, 4);
    }
    let warm = t.elapsed() / 10;
    eprintln!(
        "win-colour-picker: 9x9 capture first {:.2} ms, then {:.2} ms avg, dpi {:?}, centre {:?}",
        elapsed.as_secs_f64() * 1e3,
        warm.as_secs_f64() * 1e3,
        m.dpi,
        m.center_colour()
    );

    // Bracket single-pixel reads with two captures of the same block.
    // If the centre is animated, try nearby blocks. Never pass without a match.
    let offsets = [(0, 0), (-4, -4), (4, 4), (3, -2), (-4, 4), (4, -4)];
    for (x, y) in [(0, 0), (-64, -64), (64, 64), (64, -64), (-64, 64)] {
        let p = Point {
            x: center.x + x,
            y: center.y + y,
        };
        let before = magnifier_at(p, 4).expect("capture before sampling");
        if before.pixels.iter().any(Option::is_none) {
            continue;
        }
        let reads = offsets.map(|(dx, dy)| {
            pixel_at(Point {
                x: p.x + dx,
                y: p.y + dy,
            })
            .expect("read pixel")
        });
        if before != magnifier_at(p, 4).expect("capture after sampling") {
            continue;
        }
        for ((dx, dy), read) in offsets.into_iter().zip(reads) {
            assert_eq!(
                read,
                before.at(dx, dy),
                "pixel mismatch at {p:?} + ({dx}, {dy})"
            );
        }
        return;
    }
    panic!("no stable screen block for the magnifier comparison");
}

#[test]
fn block_past_the_screen_edge_is_masked() {
    let screen = virtual_screen();
    let corner = Point {
        x: screen.x,
        y: screen.y,
    };
    let m = match magnifier_at(corner, 4) {
        Ok(m) => m,
        Err(e) => return skip(&e),
    };
    // Left and top neighbours of the virtual-screen origin are off every monitor.
    assert_eq!(m.at(-1, 0), None);
    assert_eq!(m.at(0, -4), None);
    // At most the 5x5 quadrant right / below the origin can be on screen.
    assert!(m.pixels.iter().filter(|p| p.is_some()).count() <= 25);
}

#[test]
fn pick_under_cursor_returns_cursor_and_colour() {
    match pick_under_cursor() {
        Ok((p, colour)) => {
            assert!(virtual_screen().contains(p));
            eprintln!("win-colour-picker: cursor {p:?} colour {colour:?}");
        }
        Err(e) => skip(&e),
    }
}
