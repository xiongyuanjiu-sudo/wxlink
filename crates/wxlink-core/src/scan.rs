//! 特征扫描辅助 —— 帮人工适配新版本微信。
//!
//! # 这不是自动适配
//!
//! 试过了，不可行（详见 RVA-ADAPTATION.md）。原因是：
//!
//! - 函数序言高度模式化（24 字节匹配命中上千处）
//! - 函数体遍布 RIP 相对引用，数据段一变全变
//! - 有 7 个字节完全相同的同构函数（模板实例化）
//!
//! # 那这个工具做什么
//!
//! 把「人工适配」的效率提上去：
//!
//! 1. 给定 RVA，打印函数边界（前后 int3 填充位置）
//! 2. 打印函数前 N 条指令（人眼识别）
//! 3. 打印引用的数据（虚表、全局变量地址）
//! 4. 生成可搜索的字节模式（标注哪些字节可变）
//!
//! 用法：
//!
//! ```text
//! wxlink scan <dll路径> <rva>
//! ```

use std::path::Path;

use crate::error::{Result, WxError};

/// 一段内存区域。
#[derive(Debug, Clone, Copy)]
pub struct Region {
    pub name: &'static str,
    pub va: u32,
    pub raw_offset: u32,
    /// 虚拟大小（内存里占多少）。
    pub size: u32,
    /// 文件里实际有多少字节（BSS 段可能为 0）。读文件必须受它约束，不能拿 `size` 直接读。
    pub raw_size: u32,
}

/// 极简 PE 解析（只取需要的部分）。
pub struct PeImage {
    pub data: Vec<u8>,
    pub image_base: u64,
    pub regions: Vec<Region>,
}

impl PeImage {
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).map_err(|e| WxError::Other(format!("读 DLL 失败: {e}")))?;

        if data.len() < 0x40 || &data[0..2] != b"MZ" {
            return Err(WxError::Other("不是 PE 文件".into()));
        }

        let pe_off = u32::from_le_bytes([data[0x3C], data[0x3D], data[0x3E], data[0x3F]]) as usize;
        if pe_off + 0x18 > data.len() || &data[pe_off..pe_off + 4] != b"PE\0\0" {
            return Err(WxError::Other("PE 头无效".into()));
        }

        let coff = pe_off + 4;
        let nsections = u16::from_le_bytes([data[coff + 2], data[coff + 3]]) as usize;
        let opt_size = u16::from_le_bytes([data[coff + 16], data[coff + 17]]) as usize;

        let opt = pe_off + 24;
        if opt + 0x70 > data.len() {
            return Err(WxError::Other("可选头越界".into()));
        }
        let magic = u16::from_le_bytes([data[opt], data[opt + 1]]);
        if magic != 0x20b {
            return Err(WxError::Other(format!(
                "只支持 PE32+ (0x20b)，这个文件的optional header magic 是 0x{magic:x}"
            )));
        }
        // PE32+ 的 ImageBase 在 +0x18，8 字节
        let image_base = u64::from_le_bytes(data[opt + 0x18..opt + 0x20].try_into().unwrap());
        // SizeOfImage 在 +0x38
        let _size_of_image = u32::from_le_bytes(data[opt + 0x38..opt + 0x3C].try_into().unwrap());

        let sec_start = opt + opt_size;
        let mut regions = Vec::new();
        for i in 0..nsections {
            let s = sec_start + i * 40;
            if s + 40 > data.len() {
                break;
            }
            let mut name_bytes = [0u8; 9];
            name_bytes[..8].copy_from_slice(&data[s..s + 8]);
            let name = std::str::from_utf8(&name_bytes[..8])
                .unwrap_or("?")
                .trim_end_matches('\0')
                .to_string();
            let vsize = u32::from_le_bytes(data[s + 8..s + 12].try_into().unwrap());
            let va = u32::from_le_bytes(data[s + 12..s + 16].try_into().unwrap());
            let raw_size = u32::from_le_bytes(data[s + 16..s + 20].try_into().unwrap());
            let raw_off = u32::from_le_bytes(data[s + 20..s + 24].try_into().unwrap());

            // 段名是 'static 的限制：用 leak 处理（工具程序，无所谓）
            let leaked: &'static str = Box::leak(name.into_boxed_str());
            regions.push(Region {
                name: leaked,
                va,
                raw_offset: raw_off,
                size: if vsize > 0 { vsize } else { raw_size },
                raw_size,
            });
        }

        Ok(Self {
            data,
            image_base,
            regions,
        })
    }

    /// RVA -> 文件偏移。只映射落在文件里的部分（BSS 虚拟区不映射）。
    pub fn rva_to_offset(&self, rva: u32) -> Option<usize> {
        for r in &self.regions {
            if rva >= r.va && rva < r.va.saturating_add(r.size) {
                let delta = rva - r.va;
                if delta >= r.raw_size {
                    return None;
                }
                let off = (r.raw_offset as u64 + delta as u64) as usize;
                return (off < self.data.len()).then_some(off);
            }
        }
        None
    }

    /// 文件偏移 -> RVA。
    pub fn offset_to_rva(&self, off: usize) -> Option<u32> {
        for r in &self.regions {
            let raw_end = r.raw_offset.saturating_add(r.raw_size);
            if off >= r.raw_offset as usize && off < raw_end as usize {
                return Some(r.va + (off as u32 - r.raw_offset));
            }
        }
        None
    }

    /// 按名字找段。
    pub fn section(&self, name: &str) -> Option<&Region> {
        self.regions.iter().find(|r| r.name == name)
    }

    /// 按名字取段的文件内容（严格按 `raw_size` 截断）。
    pub fn section_bytes(&self, name: &str) -> Option<&[u8]> {
        let r = self.section(name)?;
        let start = r.raw_offset as usize;
        let end = start.checked_add(r.raw_size as usize)?;
        self.data.get(start..end)
    }

    /// 读 RVA 处的 u32（小端）。
    pub fn read_u32(&self, rva: u32) -> Option<u32> {
        let b = self.bytes_at(rva, 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// 读 RVA 处的 u64（小端）。
    pub fn read_u64(&self, rva: u32) -> Option<u64> {
        let b = self.bytes_at(rva, 8)?;
        Some(u64::from_le_bytes(b.try_into().ok()?))
    }

    /// 解析 `.pdata` 里的 RUNTIME_FUNCTION 表，返回按起点排序的 `(begin_rva, end_rva)`。
    ///
    /// 这是 x64 异常展开表，MSVC 编译的每个函数都有条目；比用 0xCC 填充猜函数边界可靠得多
    /// （尤其是启用优化后函数之间不一定有 int3）。
    pub fn pdata_functions(&self) -> Vec<(u32, u32)> {
        let Some(bytes) = self.section_bytes(".pdata") else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(bytes.len() / 12);
        for chunk in bytes.as_chunks::<12>().0 {
            let begin = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let end = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            if begin != 0 && end > begin {
                out.push((begin, end));
            }
        }
        out.sort_unstable();
        // 个别编译产物/链接器会在 .pdata 里留下重复条目；不去重会让「唯一序言/函数体」
        // 误报成多候选（同一个地址算了很多遍）。
        out.dedup();
        out
    }

    /// RVA 所在段。
    pub fn region_of(&self, rva: u32) -> Option<&Region> {
        self.regions
            .iter()
            .find(|r| rva >= r.va && rva < r.va.saturating_add(r.size))
    }

    /// RVA 是否落在某个段的虚拟范围内（只看地址，不读文件内容）。
    pub fn contains_rva(&self, rva: u32) -> bool {
        self.region_of(rva).is_some()
    }

    /// 取 RVA 处的字节。读取范围不能跨出所在段的文件数据。
    pub fn bytes_at(&self, rva: u32, len: usize) -> Option<&[u8]> {
        for r in &self.regions {
            if rva >= r.va && rva < r.va.saturating_add(r.size) {
                let delta = rva - r.va;
                if delta >= r.raw_size {
                    return None;
                }
                let end = (delta as usize).checked_add(len)?;
                if end > r.raw_size as usize {
                    return None;
                }
                let off = r.raw_offset as usize + delta as usize;
                return self.data.get(off..off + len);
            }
        }
        None
    }

    /// 找函数起点：往前找 int3 填充边界。
    ///
    /// MSVC 用 0xCC 填充函数间空隙，所以「前一个 0xCC 之后」就是函数起点。
    pub fn find_function_start(&self, rva: u32, max_back: u32) -> Option<u32> {
        // 先往前找到第一段连续 int3
        let mut r = rva;
        let mut steps = 0;
        while steps < max_back {
            let slice = self.bytes_at(r, 1)?;
            let b = *slice.first()?;
            if b != 0xCC {
                break;
            }
            r -= 1;
            steps += 1;
        }
        if steps == 0 {
            // 前面不是 int3，可能 rva 本身就是起点
            let prev = self.bytes_at(rva - 1, 1)?[0];
            if prev == 0xCC {
                return Some(rva);
            }
            return None;
        }
        Some(r + 1)
    }

    /// 找函数结束：从起点往后找第一段 int3。
    pub fn find_function_end(&self, start_rva: u32, max_len: u32) -> Option<u32> {
        let mut r = start_rva;
        let mut run = 0;
        let mut steps = 0;
        while steps < max_len {
            let slice = self.bytes_at(r, 1)?;
            let b = *slice.first()?;
            if b == 0xCC {
                run += 1;
                if run >= 3 {
                    return Some(r - run + 1);
                }
            } else {
                run = 0;
            }
            r += 1;
            steps += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real_dll() -> Option<PeImage> {
        let p = Path::new(r"C:\Program Files\Tencent\Weixin\4.1.15.56\Weixin.dll");
        if p.is_file() {
            PeImage::load(p).ok()
        } else {
            None
        }
    }

    #[test]
    fn loads_real_dll() {
        let Some(pe) = real_dll() else { return };
        assert_eq!(pe.image_base, 0x180000000);
        assert!(pe.regions.len() > 5);
    }

    #[test]
    fn rva_roundtrip() {
        let Some(pe) = real_dll() else { return };
        // .text 段的已知位置
        let b = pe.bytes_at(0x19B9D10, 4).unwrap();
        assert_eq!(b[0], 0x55); // push rbp
    }

    #[test]
    fn function_boundaries() {
        let Some(pe) = real_dll() else { return };
        let start = pe.find_function_start(0x19B9D10, 0x100);
        assert!(start.is_some(), "应该能找到函数起点");
    }
}
