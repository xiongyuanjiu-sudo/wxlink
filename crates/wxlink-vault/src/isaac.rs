//! 朋友圈 CDN 缓存的 ISAAC-64 异或流。
//!
//! 这是 Bob Jenkins 的公共领域 ISAAC-64 算法：以帖子里的媒体 key 作为单个
//! 64 位种子，初始化两轮，再取 256 字池的逆序输出、按大端字节异或。微信只加密
//! 图片的整个载荷和视频的前 128 KiB；视频后半段保持原样。这里只处理本地字节，
//! 不发起网络请求，也不打印种子或密钥。

const MASK64: u64 = u64::MAX;
const PREMIX: [u64; 8] = [
    0x647C_4677_A288_4B7C,
    0xB9F8_B322_C73A_C862,
    0x8C0E_A505_3D47_12A0,
    0xB29B_2E82_4A59_5524,
    0x82F0_53DB_8355_E0CE,
    0x48FE_4A0F_A5A0_9315,
    0xAE98_5BF2_CBFC_89ED,
    0x98F5_704F_6C44_C0AB,
];

pub const VIDEO_ENCRYPTED_BYTES: usize = 128 * 1024;

pub struct Isaac64 {
    mem: [u64; 256],
    a: u64,
    b: u64,
    c: u64,
    words: [u64; 256],
    pos: usize,
}

impl Isaac64 {
    pub fn new(seed: u64) -> Self {
        let mut mem = [0u64; 256];
        mem[0] = seed;
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = PREMIX;
        for _ in 0..2 {
            for i in (0..256).step_by(8) {
                a = a.wrapping_add(mem[i]);
                b = b.wrapping_add(mem[i + 1]);
                c = c.wrapping_add(mem[i + 2]);
                d = d.wrapping_add(mem[i + 3]);
                e = e.wrapping_add(mem[i + 4]);
                f = f.wrapping_add(mem[i + 5]);
                g = g.wrapping_add(mem[i + 6]);
                h = h.wrapping_add(mem[i + 7]);
                let mixed = mix([a, b, c, d, e, f, g, h]);
                [a, b, c, d, e, f, g, h] = mixed;
                mem[i..i + 8].copy_from_slice(&mixed);
            }
        }
        Self {
            mem,
            a: 0,
            b: 0,
            c: 0,
            words: [0; 256],
            pos: 256,
        }
    }

    fn generate(&mut self) {
        self.c = self.c.wrapping_add(1);
        self.b = self.b.wrapping_add(self.c);
        let mut a = self.a;
        let mut b = self.b;
        let mut words = [0u64; 256];
        for phase in 0..2 {
            let m = if phase == 0 { 0 } else { 128 };
            let other = if phase == 0 { 128 } else { 0 };
            let word_off = if phase == 0 { 0 } else { 128 };
            for i in (0..128).step_by(4) {
                for j in 0..4 {
                    let base = i + j;
                    let x = self.mem[base + m];
                    let mixed = match j {
                        0 => !(a ^ (a << 21)),
                        1 => a ^ (a >> 5),
                        2 => a ^ (a << 12),
                        _ => a ^ (a >> 33),
                    };
                    a = mixed.wrapping_add(self.mem[base + other]);
                    let y = a
                        .wrapping_add(b)
                        .wrapping_add(self.mem[((x >> 3) & 255) as usize]);
                    self.mem[base + m] = y;
                    b = x.wrapping_add(self.mem[((y >> 11) & 255) as usize]);
                    words[base + word_off] = b;
                }
            }
        }
        self.a = a;
        self.b = b;
        self.words = words;
        self.pos = 0;
    }

    pub fn next64(&mut self) -> u64 {
        if self.pos >= 256 {
            self.generate();
        }
        let value = self.words[255 - self.pos];
        self.pos += 1;
        value
    }
}

fn mix(mut a: [u64; 8]) -> [u64; 8] {
    // 保持与参考算法相同的更新顺序；每一步都用 wrapping 运算定义 64 位回绕。
    a[0] = a[0].wrapping_sub(a[4]);
    a[5] ^= a[7] >> 9;
    a[7] = a[7].wrapping_add(a[0]);
    a[1] = a[1].wrapping_sub(a[5]);
    a[6] ^= a[0] << 9;
    a[0] = a[0].wrapping_add(a[1]);
    a[2] = a[2].wrapping_sub(a[6]);
    a[7] ^= a[1] >> 23;
    a[1] = a[1].wrapping_add(a[2]);
    a[3] = a[3].wrapping_sub(a[7]);
    a[0] ^= a[2] << 15;
    a[2] = a[2].wrapping_add(a[3]);
    a[4] = a[4].wrapping_sub(a[0]);
    a[1] ^= a[3] >> 14;
    a[3] = a[3].wrapping_add(a[4]);
    a[5] = a[5].wrapping_sub(a[1]);
    a[2] ^= a[4] << 20;
    a[4] = a[4].wrapping_add(a[5]);
    a[6] = a[6].wrapping_sub(a[2]);
    a[3] ^= a[5] >> 17;
    a[5] = a[5].wrapping_add(a[6]);
    a[7] = a[7].wrapping_sub(a[3]);
    a[4] ^= a[6] << 14;
    a[6] = a[6].wrapping_add(a[7]);
    let _ = MASK64;
    a
}

pub fn isaac64_keystream(seed: u64, length: usize) -> Vec<u8> {
    let mut rng = Isaac64::new(seed);
    let mut out = Vec::with_capacity(length);
    while out.len() < length {
        let word = rng.next64().to_be_bytes();
        let take = (length - out.len()).min(8);
        out.extend_from_slice(&word[..take]);
    }
    out
}

/// 原地解密朋友圈媒体；视频只处理前 128 KiB，其余字节保持不变。
pub fn decrypt_moments_media(data: &mut [u8], seed: u64, video: bool) {
    let limit = if video {
        data.len().min(VIDEO_ENCRYPTED_BYTES)
    } else {
        data.len()
    };
    let mut rng = Isaac64::new(seed);
    let mut offset = 0;
    while offset < limit {
        let word = rng.next64().to_be_bytes();
        let take = (limit - offset).min(8);
        for i in 0..take {
            data[offset + i] ^= word[i];
        }
        offset += take;
    }
}

pub fn sniff_media_format(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if data.starts_with(b"wxgf") {
        return Some("wxgf");
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("webp");
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        return Some(match &data[8..12] {
            b"heic" | b"heix" | b"hevc" | b"mif1" => "heic",
            _ => "mp4",
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn isaac64_matches_reference_vectors() {
        assert_eq!(
            hex(&isaac64_keystream(0, 32)),
            "9d39247e33776d412af7398005aaa5c744db0150246235479c15f73e62a76ae2"
        );
        assert_eq!(
            hex(&isaac64_keystream(1, 32)),
            "e19ed5d2ca98af2da7a18d07cab39b52a0ab0232d180af1472b36dcf1af5e46f"
        );
        assert_eq!(
            hex(&isaac64_keystream(9_582_828_648_172_248_965, 32)),
            "61adaa039987f67611c7521c4ecf777c39048a05918d7a508e71814407d22084"
        );
    }

    #[test]
    fn decrypt_is_involution_and_stream_matches_bulk() {
        for seed in [0u64, 1, 42, u64::MAX] {
            let plain: Vec<u8> = (0..4099).map(|i| (i * 31 + 7) as u8).collect();
            let mut data = plain.clone();
            decrypt_moments_media(&mut data, seed, false);
            assert_ne!(data, plain);
            let stream = isaac64_keystream(seed, plain.len());
            let expected: Vec<u8> = plain
                .iter()
                .zip(&stream)
                .map(|(byte, mask)| byte ^ mask)
                .collect();
            assert_eq!(data, expected);
            decrypt_moments_media(&mut data, seed, false);
            assert_eq!(data, plain);
        }
    }

    #[test]
    fn video_decrypt_leaves_tail_untouched() {
        let original: Vec<u8> = (0..VIDEO_ENCRYPTED_BYTES + 97)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut data = original.clone();
        decrypt_moments_media(&mut data, 123_456, true);
        assert_eq!(
            &data[VIDEO_ENCRYPTED_BYTES..],
            &original[VIDEO_ENCRYPTED_BYTES..]
        );
        assert_ne!(
            &data[..VIDEO_ENCRYPTED_BYTES],
            &original[..VIDEO_ENCRYPTED_BYTES]
        );
        decrypt_moments_media(&mut data, 123_456, true);
        assert_eq!(data, original);
    }

    #[test]
    fn sniffs_common_image_and_video_magic() {
        assert_eq!(sniff_media_format(b"\xff\xd8\xff\xe0rest"), Some("jpg"));
        assert_eq!(sniff_media_format(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(sniff_media_format(b"RIFF0000WEBPrest"), Some("webp"));
        assert_eq!(sniff_media_format(b"\0\0\0\x18ftypheic"), Some("heic"));
        assert_eq!(sniff_media_format(b"\0\0\0\x18ftypisom"), Some("mp4"));
        assert_eq!(sniff_media_format(b"not media"), None);
    }
}
