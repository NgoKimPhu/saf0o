//! The QR code of an address. An address has 42 characters, which fills a code of version 3 with error correction M.

const SIZE: usize = 29;
/// Light space around the code, in modules.
const QUIET: usize = 4;
const DATA: usize = 44;
const CHECK: usize = 26;

/// `None` if the text does not fit.
pub fn encode(text: &str) -> Option<[[bool; SIZE]; SIZE]> {
    if text.len() > DATA - 2 {
        return None;
    }
    let mut data = vec![0x40 | (text.len() >> 4) as u8];
    let mut rest = (text.len() << 4) as u8;
    for byte in text.bytes().chain([0]) {
        data.push(rest | byte >> 4);
        rest = byte << 4;
    }
    data.extend([0xec, 0x11].iter().cycle().take(DATA.saturating_sub(data.len())));
    data.extend(check(&data));

    let mut dark = [[false; SIZE]; SIZE];
    let mut fixed = dark;
    let mut set = |x: usize, y: usize, on: bool| (dark[y][x], fixed[y][x]) = (on, true);
    for i in 0..SIZE {
        set(6, i, i % 2 == 0);
        set(i, 6, i % 2 == 0);
    }
    for (left, top) in [(0i32, 0i32), (SIZE as i32 - 7, 0), (0, SIZE as i32 - 7)] {
        for (dx, dy) in (-1..8).flat_map(|dy| (-1..8).map(move |dx| (dx, dy))) {
            let (Ok(x), Ok(y)) = (usize::try_from(left + dx), usize::try_from(top + dy)) else { continue };
            if x < SIZE && y < SIZE {
                let ring = (dx - 3).abs().max((dy - 3).abs());
                set(x, y, ring != 2 && ring != 4);
            }
        }
    }
    for (dx, dy) in (0..5usize).flat_map(|dy| (0..5usize).map(move |dx| (dx, dy))) {
        set(20 + dx, 20 + dy, dx.abs_diff(2).max(dy.abs_diff(2)) != 1);
    }
    // Error correction M and mask 0, with their own error correction.
    // ponytail: always mask 0. The standard picks the best of eight, which only helps a bad camera.
    for i in 0..15 {
        let on = 0b101010000010010 >> i & 1 == 1;
        match i {
            0..=5 => set(8, i, on),
            6 | 7 => set(8, i + 1, on),
            8 => set(7, 8, on),
            _ => set(14 - i, 8, on),
        }
        if i < 8 { set(SIZE - 1 - i, 8, on) } else { set(8, SIZE - 15 + i, on) }
    }
    set(8, SIZE - 8, true);

    let mut bits = data.iter().flat_map(|byte| (0..8).rev().map(move |i| byte >> i & 1 == 1));
    let columns = (0..SIZE).rev().filter(|x| *x != 6).collect::<Vec<_>>();
    for (turn, pair) in columns.chunks(2).enumerate() {
        for step in 0..SIZE {
            let y = if turn % 2 == 0 { SIZE - 1 - step } else { step };
            for &x in pair {
                if !fixed[y][x] {
                    dark[y][x] = bits.next().unwrap_or(false) ^ ((x + y) % 2 == 0);
                }
            }
        }
    }
    Some(dark)
}

/// Reed-Solomon error correction.
fn check(data: &[u8]) -> [u8; CHECK] {
    let multiply =
        |a: u8, b: u8| (0..8).rev().fold(0u8, |sum, i| (sum << 1) ^ ((sum >> 7) * 0x1d) ^ ((b >> i & 1) * a));
    let mut divisor = [0u8; CHECK];
    divisor[CHECK - 1] = 1;
    let mut root = 1;
    for _ in 0..CHECK {
        for i in 0..CHECK {
            divisor[i] = multiply(divisor[i], root) ^ divisor.get(i + 1).unwrap_or(&0);
        }
        root = multiply(root, 2);
    }
    let mut rest = [0u8; CHECK];
    for byte in data {
        let factor = byte ^ rest[0];
        rest.rotate_left(1);
        rest[CHECK - 1] = 0;
        rest.iter_mut().zip(divisor).for_each(|(rest, part)| *rest ^= multiply(part, factor));
    }
    rest
}

pub fn image(text: &str) -> slint::Image {
    let side = SIZE + 2 * QUIET;
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(side as u32, side as u32);
    let code = encode(text).unwrap_or([[false; SIZE]; SIZE]);
    for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i % side).wrapping_sub(QUIET), (i / side).wrapping_sub(QUIET));
        let dark = code.get(y).and_then(|row| row.get(x)).is_some_and(|on| *on);
        *pixel = if dark { slint::Rgb8Pixel::new(0, 0, 0) } else { slint::Rgb8Pixel::new(255, 255, 255) };
    }
    slint::Image::from_rgb8(pixels)
}

#[cfg(test)]
mod tests {
    /// Money goes to whatever a phone reads here, so the code must equal the one of an independent encoder:
    /// `uqr` 0.1.3, `encode(text, { ecc: 'M', maskPattern: 0, border: 0 })`, one number per row.
    #[test]
    fn equals_an_independent_encoder() {
        let code = super::encode("0x9a91D79cB7d27D71e109F4Dfd177475e1d35dD02").unwrap();
        let rows = code.map(|row| row.iter().fold(0u32, |sum, dark| sum << 1 | u32::from(*dark)));
        assert_eq!(rows, ROWS);
        assert!(super::encode(&"0".repeat(43)).is_none());
    }

    const ROWS: [u32; 29] = [
        532690047, 274081601, 390989149, 390144349, 391717725, 273677889, 534074751, 125440, 356548626, 201558219,
        115474671, 127318664, 22157416, 512792685, 30345293, 454278122, 32426328, 218220873, 367673583, 245144162,
        382717429, 1887505, 532731733, 273334043, 391663096, 391089459, 391187321, 273423626, 534383947,
    ];
}
