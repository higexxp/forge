use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Color,
    widgets::{Block, Widget},
};

/// ブレイル文字のドット配置:
///   左列       | 右列
///   dot1=0x01 | dot4=0x08  (行0, 上)
///   dot2=0x02 | dot5=0x10  (行1)
///   dot3=0x04 | dot6=0x20  (行2)
///   dot7=0x40 | dot8=0x80  (行3, 下)
const LEFT_DOTS: [u8; 4] = [0x01, 0x02, 0x04, 0x40];
const RIGHT_DOTS: [u8; 4] = [0x08, 0x10, 0x20, 0x80];

/// グリッドライン位置（下からの割合 %）
const GRIDLINE_PCTS: [usize; 3] = [25, 50, 75];

fn braille_char(bits: u8) -> char {
    char::from_u32(0x2800 | bits as u32).unwrap_or(' ')
}

/// btop風の塗りつぶしエリアグラフ（ブレイル文字で描画）。
/// data は 0.0..=100.0 の値の配列。
pub struct BrailleGraph<'a> {
    data: &'a [f64],
    color: Color,
    block: Option<Block<'a>>,
}

impl<'a> BrailleGraph<'a> {
    pub fn new(data: &'a [f64]) -> Self {
        Self {
            data,
            color: Color::Cyan,
            block: None,
        }
    }

    pub fn color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    pub fn block(mut self, block: Block<'a>) -> Self {
        self.block = Some(block);
        self
    }
}

impl Widget for BrailleGraph<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // ブロック枠を描画し、内側領域を取得
        let inner = self.block.as_ref().map_or(area, |b| b.inner(area));
        if let Some(b) = self.block {
            b.render(area, buf);
        }

        if inner.width == 0 || inner.height == 0 || self.data.len() < 2 {
            return;
        }

        let w = inner.width as usize;
        let h = inner.height as usize;
        // ブレイル1文字 = 横2ピクセル x 縦4ピクセル
        let pixel_cols = w * 2;
        let pixel_rows = h * 4;

        // 各ピクセル列に対して「下から何ピクセル分を塗るか」を計算
        let heights: Vec<usize> = (0..pixel_cols)
            .map(|px| {
                // データ配列をピクセル幅に線形補間でマッピング
                let t = px as f64 / (pixel_cols - 1).max(1) as f64;
                let fi = t * (self.data.len() - 1) as f64;
                let i0 = fi.floor() as usize;
                let i1 = (i0 + 1).min(self.data.len() - 1);
                let val = self.data[i0] + (self.data[i1] - self.data[i0]) * (fi - i0 as f64);
                (val.clamp(0.0, 100.0) / 100.0 * pixel_rows as f64).round() as usize
            })
            .collect();

        // グリッドライン位置をピクセル行（上から）で事前計算
        // 25%線 = 下から25% = 上から75%, etc.
        let gridline_rows: Vec<(usize, usize)> = GRIDLINE_PCTS.iter().map(|&pct| {
            let pixel_row = pixel_rows * (100 - pct) / 100;
            (pixel_row / 4, pixel_row % 4) // (char_row, dot_row)
        }).collect();

        // 各文字セルのブレイルビットを計算して書き込む
        for char_col in 0..w {
            for char_row in 0..h {
                let mut bits = 0u8;

                for dot_row in 0..4usize {
                    // pixel_row: 0=上端, pixel_rows-1=下端
                    let pixel_row = char_row * 4 + dot_row;
                    // 下端からの距離（1=最下行, pixel_rows=最上行）
                    let dist_from_bottom = pixel_rows - pixel_row;

                    if dist_from_bottom <= heights[char_col * 2] {
                        bits |= LEFT_DOTS[dot_row];
                    }
                    if dist_from_bottom <= heights[char_col * 2 + 1] {
                        bits |= RIGHT_DOTS[dot_row];
                    }
                }

                // このセルが含むグリッドラインのビットを計算
                let mut gridline_bits = 0u8;
                for &(gl_char_row, gl_dot_row) in &gridline_rows {
                    if char_row == gl_char_row {
                        gridline_bits |= LEFT_DOTS[gl_dot_row] | RIGHT_DOTS[gl_dot_row];
                    }
                }

                let x = inner.left() + char_col as u16;
                let y = inner.top() + char_row as u16;
                if let Some(cell) = buf.cell_mut((x, y)) {
                    if bits != 0 {
                        // 塗りつぶしあり: グラフ色でグリッドラインビットも合成
                        cell.set_char(braille_char(bits | gridline_bits));
                        cell.set_fg(self.color);
                    } else if gridline_bits != 0 {
                        // 空セルにグリッドラインのみ: 薄いグレーで表示
                        cell.set_char(braille_char(gridline_bits));
                        cell.set_fg(Color::Rgb(60, 60, 60));
                    } else {
                        cell.set_char(braille_char(0));
                        cell.set_fg(self.color);
                    }
                }
            }
        }
    }
}
