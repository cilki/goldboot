//! The grid of blocks behind the progress of a write or verification: one
//! square per cluster of the image, or per run of clusters when there are
//! more of them than fit on the screen.

use super::state::{BlockState, WriteProgress};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Side of a block and the gap between blocks, in logical pixels
const BLOCK_SIZE: f32 = 10.0;
const BLOCK_SPACING: f32 = 2.0;

fn color(state: BlockState) -> Rgba8Pixel {
    let (r, g, b, a) = match state {
        BlockState::Pending => (0x4a, 0x4a, 0x4a, 100),
        BlockState::Writing | BlockState::Verifying => (0xc8, 0xab, 0x37, 255),
        BlockState::UpToDate => (0x3a, 0x5a, 0x8a, 255),
        BlockState::Written | BlockState::Verified => (0x5a, 0x8a, 0x5a, 255),
        BlockState::Failed => (0xaa, 0x33, 0x33, 255),
    };
    Rgba8Pixel { r, g, b, a }
}

/// Draw the grid into an image of the given size in physical pixels.
pub fn render(
    progress: &WriteProgress,
    width: u32,
    height: u32,
    scale: f32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let block = (BLOCK_SIZE * scale).round().max(1.0) as u32;
    let stride = block + (BLOCK_SPACING * scale).round().max(1.0) as u32;
    let cols = (width / stride) as usize;
    let rows = (height / stride) as usize;
    let cells = cols * rows;
    let count = progress.cluster_count;
    if cells == 0 || count == 0 {
        return buffer;
    }
    let start_x = (width - cols as u32 * stride) / 2;
    let start_y = (height - rows as u32 * stride) / 2;

    let pixels = buffer.make_mut_slice();
    for cell in 0..cells {
        let state = if count >= cells {
            let start = cell * count / cells;
            let end = ((cell + 1) * count / cells).min(count);
            aggregate(&progress.block_states[start..end])
        } else {
            match progress.block_states.get(cell * count / cells) {
                Some(state) => *state,
                None => continue,
            }
        };
        let color = color(state);
        let x = start_x + (cell % cols) as u32 * stride;
        let y = start_y + (cell / cols) as u32 * stride;
        for row in y..y + block {
            let offset = (row * width + x) as usize;
            pixels[offset..offset + block as usize].fill(color);
        }
    }
    buffer
}

/// Pick the most "interesting" state from a run of blocks.
fn aggregate(states: &[BlockState]) -> BlockState {
    if states.contains(&BlockState::Failed) {
        BlockState::Failed
    } else if let Some(&active) = states
        .iter()
        .find(|&&s| s == BlockState::Writing || s == BlockState::Verifying)
    {
        active
    } else if states.contains(&BlockState::Written) {
        BlockState::Written
    } else if states.contains(&BlockState::Verified) {
        BlockState::Verified
    } else if states.contains(&BlockState::Pending) || states.is_empty() {
        BlockState::Pending
    } else {
        BlockState::UpToDate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_drawn_in_their_state() {
        let mut progress = WriteProgress::new(4, 512);
        progress.record_cluster(0, Some(true));
        progress.record_cluster(1, None);
        // Room for exactly two blocks per row and two rows at scale 1
        let image = render(&progress, 24, 24, 1.0);
        let pixel = |x: usize, y: usize| image.as_slice()[y * 24 + x];
        assert_eq!(pixel(0, 0), color(BlockState::Written));
        assert_eq!(pixel(12, 0), color(BlockState::Writing));
        assert_eq!(pixel(0, 12), color(BlockState::Pending));
        // The gaps stay empty
        assert_eq!(pixel(10, 0).a, 0);
    }

    #[test]
    fn runs_of_blocks_show_their_worst_state() {
        use BlockState::*;
        assert_eq!(aggregate(&[Written, Failed, Pending]), Failed);
        assert_eq!(aggregate(&[UpToDate, Verifying]), Verifying);
        assert_eq!(aggregate(&[UpToDate, Pending]), Pending);
        assert_eq!(aggregate(&[UpToDate, UpToDate]), UpToDate);
    }
}
