use ratatui::Terminal;
use ratatui::backend::TestBackend;
use unicode_width::UnicodeWidthStr;

use baro_tui::app::AppState;
use baro_tui::ui;

pub(crate) fn buffer_row_text(buf: &ratatui::buffer::Buffer, y: u16, x_end: u16) -> String {
    let mut row = String::new();
    let mut skip = 0_usize;
    for x in 0..x_end {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if let Some(cell) = buf.cell((x, y)) {
            let sym = cell.symbol();
            let w = sym.width();
            if w > 1 {
                skip = w - 1;
            }
            row.push_str(sym);
        }
    }
    row
}

pub(crate) fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = match Terminal::new(backend) {
        Ok(term) => term,
        Err(never) => match never {},
    };
    if let Err(never) = terminal.draw(|frame| ui::render(frame, state)) {
        match never {}
    }
    let buf = terminal.backend().buffer();

    let mut out = String::new();
    for y in 0..height {
        out.push_str(&buffer_row_text(buf, y, width));
        out.push('\n');
    }
    out
}

pub(crate) fn assert_no_box_corners(rendered: &str) {
    for corner in ['┌', '┐', '└', '┘', '╭', '╮', '╰', '╯'] {
        assert!(
            !rendered.contains(corner),
            "found forbidden box corner '{corner}' in:\n{rendered}"
        );
    }
}
