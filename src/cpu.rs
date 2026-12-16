//! CPU の配置: このソフト (Spout の受信・音声の取り込み・CoreAudio AAC) と ffmpeg を、VRChat の
//! じゃまにならない CPU にまとめて置く。vrchat_live (easy-audio-streamer-rs) の cpu.rs をもとに、録画向けに変えたもの。
//!
//! 実時間が大事で、CPU の計算は少ないが、4K60fps のフレーム (約 2GB/秒) をメモリーで何度も写すので、
//! 1 コアあたりの転送の速さが要る。i9-14900K で測ると (4K + プロキシ、1 フレームの書き込み時間):
//! P コアの HT の仮想スレッドだけ 4.9ms・E コア全部 + P コアの仮想スレッド 5.0ms・E コア全部 14.9ms・
//! E コアの 4 個組 1 つ 19.0ms (60fps に間に合わない)。そのため、E コアの組 1 つには絞らず、
//! E コアには P コアの仮想スレッドを足す (P コアの物理スレッドは VRChat に空けておく)。
//!
//! 「なるべく遠くの、空いていそうな、まとまった CPU」に置き、その中から出ない。
//! たまに境目をまたぐのは構わないが、何度もまたぐと遅くなる境目を、外側から順に見る。
//!
//! 1. ソケット・NUMA ノード (と Windows のプロセッサ グループ): 1 つのノードの中だけを使う
//! 2. L3 キャッシュ: 1 つの L3 を共有する CPU だけを使う (AMD の CCD / CCX はここで分かれる)
//! 3. コアの種類: Intel は P コア・E コア・LP E コア (効率の段階 `EfficiencyClass` と L3 の有無で見分ける)。
//!    AMD は CCD ごと、3D V-Cache の有無 (L3 の大きさ)、Zen c コア (効率の段階)
//! 4. HT / SMT: 自分だけで使える CPU のまとまりがあれば、各コアの 1 本目 (物理スレッド) だけを使う。
//!    無ければ (CCD 1 つ・P コアだけ) 、ほかの処理が使う 1 本目を避けて 2 本目 (仮想スレッド) だけを使う。
//!    E コアを使うときは、同じ L3 にある P コアの 2 本目 (仮想スレッド) も足す (上の測定のとおり、E コアだけでは足りない)
//!
//! 置き方:
//! - このソフト自身: CPU セット (`SetProcessDefaultCpuSets`)。子のプロセスに引き継がれないので、
//!   このソフトから開いたブラウザなどまで同じ CPU に閉じ込めない
//! - ffmpeg: すべて入れているジョブ オブジェクトに、CPU の割り当て (`JobObjectGroupInformationEx`) を付ける
//! - 論理 CPU が 64 を超える PC (プロセッサ グループが複数) では、Windows 11 ならグループをまたいで選ぶ
//!   (2 ソケットでソケットごとにグループが分かれていても、別のソケットを選べる)。Windows 10 は今のグループの中だけ

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Intel,
    Amd,
    Other,
}

/// 論理 CPU 1 つ
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalCpu {
    /// プロセッサ グループ (論理 CPU が 64 を超えると複数になる)
    pub group: u16,
    /// グループの中の番号 (affinity のビットの位置)
    pub number: u8,
    /// 物理コアの番号 (トポロジー全体で一意)
    pub core: usize,
    /// コアの中の何本目のスレッドか (0 = 物理スレッド、1 = HT / SMT の仮想スレッド)
    pub smt_rank: u8,
    /// 効率の段階 (Windows の EfficiencyClass。大きいほど速いコア。全部同じならハイブリッドでない)
    pub efficiency: u8,
    /// L2 キャッシュの番号 (共有しているコアは同じ番号)
    pub l2: Option<usize>,
    /// L3 キャッシュの番号 (無いコアは None。Meteor Lake の LP E コアなど)
    pub l3: Option<usize>,
    pub node: u32,
    pub package: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Topology {
    pub cpus: Vec<LogicalCpu>,
    /// L3 の番号ごとの大きさ (KB)
    pub l3_kb: BTreeMap<usize, u32>,
    pub vendor: Option<Vendor>,
    pub brand: String,
}

/// 決めた置き場所
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub group: u16,
    /// グループの中の論理 CPU の番号
    pub numbers: Vec<u8>,
    /// ログに出す説明
    pub description: String,
}

impl Placement {
    pub fn mask(&self) -> u64 {
        self.numbers.iter().fold(0u64, |m, n| m | (1u64 << n))
    }
}

/// 同じ L3・同じ種類のコアのまとまり
#[derive(Clone, Debug)]
struct Domain {
    group: u16,
    node: u32,
    package: usize,
    l3: Option<usize>,
    l3_kb: u32,
    efficiency: u8,
    cpus: Vec<LogicalCpu>,
}

impl Domain {
    fn cores(&self) -> BTreeSet<usize> {
        self.cpus.iter().map(|c| c.core).collect()
    }
    fn has_smt(&self) -> bool {
        self.cpus.iter().any(|c| c.smt_rank > 0)
    }
    /// 先頭の論理 CPU (グループ, 番号)
    fn first_number(&self) -> (u16, u8) {
        self.cpus.iter().map(|c| (c.group, c.number)).min().unwrap_or((0, 0))
    }
    fn contains_cpu0(&self) -> bool {
        self.cpus.iter().any(|c| c.group == 0 && c.number == 0)
    }
}

/// 論理 CPU の番号の並びを「28〜31」「16, 18, 20」のように書く
fn numbers_text(ns: &[u8]) -> String {
    let mut v = ns.to_vec();
    v.sort_unstable();
    if v.len() >= 2 && v.windows(2).all(|w| w[1] == w[0] + 1) {
        format!("{}〜{}", v[0], v[v.len() - 1])
    } else {
        v.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
    }
}

fn mb(kb: u32) -> String {
    if kb.is_multiple_of(1024) { format!("{} MB", kb / 1024) } else { format!("{:.1} MB", kb as f64 / 1024.0) }
}

impl Topology {
    /// 見つけた構成の要約 (ログ用)
    pub fn summary(&self) -> String {
        let cores: BTreeMap<usize, (u8, bool)> = self.cpus.iter().fold(BTreeMap::new(), |mut m, c| {
            let e = m.entry(c.core).or_insert((c.efficiency, false));
            e.1 |= c.smt_rank > 0;
            m
        });
        let mut by_class: BTreeMap<u8, (usize, bool)> = BTreeMap::new();
        for (eff, smt) in cores.values() {
            let e = by_class.entry(*eff).or_default();
            e.0 += 1;
            e.1 |= smt;
        }
        let classes: Vec<String> = by_class
            .iter()
            .rev()
            .map(|(eff, (n, smt))| format!("効率 {eff}: {n} コア{}", if *smt { " (HT/SMT)" } else { "" }))
            .collect();
        let l3: Vec<String> = self.l3_kb.values().map(|kb| mb(*kb)).collect();
        let nodes: BTreeSet<u32> = self.cpus.iter().map(|c| c.node).collect();
        let packages: BTreeSet<usize> = self.cpus.iter().map(|c| c.package).collect();
        format!(
            "{} / 論理 CPU {}・{} / L3 {} / ソケット {}・NUMA ノード {}",
            if self.brand.is_empty() { "CPU" } else { &self.brand },
            self.cpus.len(),
            classes.join("・"),
            if l3.is_empty() { "なし".into() } else { l3.join(" + ") },
            packages.len(),
            nodes.len()
        )
    }

    /// このソフトと ffmpeg を置く CPU を決める。`only_group` なら、そのプロセッサ グループの中だけで選ぶ
    /// (None なら全部のグループから。選ぶのは 1 つのグループの中のまとまり)。分けて置けないときは理由を返す
    pub fn plan(&self, only_group: Option<u16>) -> Result<Placement, String> {
        let cpus: Vec<&LogicalCpu> =
            self.cpus.iter().filter(|c| only_group.is_none_or(|g| c.group == g) && c.number < 64).collect();
        if cpus.len() < 2 {
            return Err("論理 CPU が少ないので OS に任せます".into());
        }
        // 1〜3: ノード・L3・コアの種類でまとまりに分ける
        let mut map: BTreeMap<(u16, u32, Option<usize>, u8), Domain> = BTreeMap::new();
        for c in &cpus {
            let d = map.entry((c.group, c.node, c.l3, c.efficiency)).or_insert_with(|| Domain {
                group: c.group,
                node: c.node,
                package: c.package,
                l3: c.l3,
                l3_kb: c.l3.and_then(|i| self.l3_kb.get(&i).copied()).unwrap_or(0),
                efficiency: c.efficiency,
                cpus: Vec::new(),
            });
            d.cpus.push((*c).clone());
        }
        let domains: Vec<Domain> = map.into_values().collect();
        let classes: BTreeSet<u8> = domains.iter().map(|d| d.efficiency).collect();
        let min_class = *classes.iter().next().unwrap_or(&0);
        let any_l3 = domains.iter().any(|d| d.l3.is_some());

        // ほかの重い処理が使うと考えるまとまり: いちばん速い種類、L3 が大きい (3D V-Cache)、CPU 0 を含む、番号が若い
        let fg = domains
            .iter()
            .enumerate()
            .max_by_key(|(_, d)| (d.efficiency, d.l3_kb, d.contains_cpu0(), std::cmp::Reverse(d.first_number())))
            .map(|(i, _)| i)
            .unwrap_or(0);
        let fg_domain = &domains[fg];

        // LP E コアらしいか: いちばん遅い段階で、段階が 3 つ以上ある / ほかには L3 があるのに L3 が無い
        let lpe_like = |d: &Domain| (classes.len() >= 3 && d.efficiency == min_class) || (d.l3.is_none() && any_l3);

        // 自分だけで使うまとまり: 2 コア以上 > LP E コアでない > 遅い種類 > L3 が小さい > CPU 0 を含まない > 後ろのもの
        let bg = domains
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != fg)
            .max_by_key(|(_, d)| {
                (
                    d.cores().len() >= 2,
                    !lpe_like(d),
                    std::cmp::Reverse(d.efficiency),
                    std::cmp::Reverse(d.l3_kb),
                    !d.contains_cpu0(),
                    d.node,
                    d.first_number(),
                )
            })
            .map(|(_, d)| d.clone());

        let Some(dom) = bg else {
            // 分けられるまとまりが無い: HT/SMT があれば仮想スレッドだけを使う
            if fg_domain.has_smt() {
                let numbers: Vec<u8> = fg_domain.cpus.iter().filter(|c| c.smt_rank > 0).map(|c| c.number).collect();
                if numbers.len() >= 6 {
                    let what = if self.vendor == Some(Vendor::Amd) { "SMT" } else { "HT" };
                    return Ok(Placement {
                        group: fg_domain.group,
                        description: format!(
                            "CPU のまとまりが 1 つなので、各コアの {what} の仮想スレッド {} 個 (論理 CPU {}) で動かします",
                            numbers.len(),
                            numbers_text(&numbers)
                        ),
                        numbers,
                    });
                }
            }
            return Err("分けて使える CPU が無いので OS に任せます".into());
        };

        // (vrchat_live の「L2 を共有する E コアの 4 個組 1 つにまとめる」は、録画では転送が間に合わないのでしない)
        let chosen = dom.cpus.clone();

        // 4: 自分だけのまとまりなので、HT/SMT があれば物理スレッドだけ
        let smt = chosen.iter().any(|c| c.smt_rank > 0);
        let mut numbers: Vec<u8> = chosen.iter().filter(|c| c.smt_rank == 0).map(|c| c.number).collect();
        numbers.sort_unstable();
        if numbers.len() < 2 {
            numbers = dom.cpus.iter().map(|c| c.number).collect();
            numbers.sort_unstable();
        }
        let own_count = numbers.len();

        // 効率重視のコア (E コアなど) を使うときは、同じ L3 にある速いコアの 2 本目 (HT の仮想スレッド) も足す。
        // 物理スレッドは VRChat に空けたまま、フレームの転送に要る速さを補う
        let siblings: Vec<u8> = if dom.efficiency < fg_domain.efficiency && dom.l3.is_some() && dom.l3 == fg_domain.l3 && fg_domain.group == dom.group {
            fg_domain.cpus.iter().filter(|c| c.smt_rank > 0).map(|c| c.number).collect()
        } else {
            Vec::new()
        };
        // 効率重視のコアだけになる場合: 測定で足りなかった構成 (HT を切った Alder/Raptor Lake の E コア、LP E コアだけ) は OS に任せる。
        // Core Ultra (Arrow Lake など) の E コアは 1 コアが速いので、8 コア以上あればそのまま使う
        if siblings.is_empty() && dom.efficiency < fg_domain.efficiency && self.vendor == Some(Vendor::Intel) {
            let fast_e_cores = self.brand.to_ascii_uppercase().contains("ULTRA") && own_count >= 8 && !lpe_like(&dom);
            if !fast_e_cores {
                return Err("効率重視のコアだけでは 4K の転送が間に合わないため OS に任せます".into());
            }
        }
        numbers.extend(&siblings);
        // 4K60fps のフレームの転送には論理 CPU が 6 個以上要る。物理スレッドだけで足りなければ、そのまとまりの仮想スレッドも使う
        const MIN_CPUS: usize = 6;
        let mut own_count = own_count;
        let mut used_own_smt = false;
        if numbers.len() < MIN_CPUS && smt {
            numbers = dom.cpus.iter().map(|c| c.number).chain(siblings.iter().copied()).collect();
            own_count = dom.cpus.len();
            used_own_smt = true;
        }
        if numbers.len() < MIN_CPUS {
            return Err("分けて使える CPU が少ないので OS に任せます".into());
        }
        numbers.sort_unstable();

        // 説明
        let vendor = self.vendor.unwrap_or(Vendor::Other);
        let kind = if dom.efficiency < fg_domain.efficiency {
            match vendor {
                Vendor::Intel if lpe_like(&dom) => "LP E コア".to_string(),
                Vendor::Intel => "E コア".to_string(),
                Vendor::Amd => format!("効率重視のコア (L3 {})", mb(dom.l3_kb)),
                Vendor::Other => "効率重視のコア".to_string(),
            }
        } else if dom.package != fg_domain.package {
            format!("別のソケット (NUMA ノード {})", dom.node)
        } else if dom.node != fg_domain.node {
            format!("別の NUMA ノード ({})", dom.node)
        } else if vendor == Vendor::Amd {
            let vcache = if fg_domain.l3_kb > dom.l3_kb { "、3D V-Cache の無い側" } else { "" };
            format!("2 つ目以降の CCD/CCX (L3 {}{vcache})", mb(dom.l3_kb))
        } else {
            format!("別の L3 キャッシュ ({})", mb(dom.l3_kb))
        };
        let mut parts = vec![kind];
        if used_own_smt {
            parts.push(format!("論理 CPU {own_count} 個"));
        } else if smt {
            parts.push(format!("物理スレッド {own_count} 個"));
        } else {
            parts.push(format!("{own_count} コア"));
        }
        if !siblings.is_empty() {
            let what = if vendor == Vendor::Amd { "SMT" } else { "HT" };
            parts.push(format!("速いコアの {what} の仮想スレッド {} 個", siblings.len()));
        }
        let group_note = if self.cpus.iter().any(|c| c.group != dom.group) { format!("グループ {} の", dom.group) } else { String::new() };
        Ok(Placement {
            group: dom.group,
            description: format!("{} ({group_note}論理 CPU {}) で動かします", parts.join("・"), numbers_text(&numbers)),
            numbers,
        })
    }
}

// ---------------------------------------------------------------- Windows: 調べる・当てはめる

/// CPUID でメーカーと名前を読む
fn cpuid_info() -> (Option<Vendor>, String) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        let v = __cpuid(0);
        let mut id = Vec::with_capacity(12);
        for r in [v.ebx, v.edx, v.ecx] {
            id.extend_from_slice(&r.to_le_bytes());
        }
        let vendor = match &id[..] {
            b"GenuineIntel" => Vendor::Intel,
            b"AuthenticAMD" => Vendor::Amd,
            _ => Vendor::Other,
        };
        let mut brand = Vec::with_capacity(48);
        if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
            for leaf in 0x8000_0002u32..=0x8000_0004 {
                let r = __cpuid(leaf);
                for x in [r.eax, r.ebx, r.ecx, r.edx] {
                    brand.extend_from_slice(&x.to_le_bytes());
                }
            }
        }
        let brand = String::from_utf8_lossy(&brand).trim_matches(char::from(0)).trim().to_string();
        (Some(vendor), brand)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        (None, String::new())
    }
}

fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// GROUP_AFFINITY の並び (Mask: u64, Group: u16, 予約 6 バイト) を (グループ, マスク) に。`count` が 0 なら 1 つ (古い Windows)
fn group_masks(b: &[u8], at: usize, count: u16) -> Vec<(u16, u64)> {
    (0..count.max(1) as usize)
        .filter_map(|i| {
            let p = at + i * 16;
            Some((read_u16(b, p + 8)?, read_u64(b, p)?))
        })
        .collect()
}

fn bits(mask: u64) -> impl Iterator<Item = u8> {
    (0..64u8).filter(move |i| mask & (1u64 << i) != 0)
}

/// `GetLogicalProcessorInformationEx(RelationAll)` の結果を読む
pub fn parse_slpi(buf: &[u8]) -> Topology {
    // (グループ, 番号) → 論理 CPU
    let mut cpus: BTreeMap<(u16, u8), LogicalCpu> = BTreeMap::new();
    let mut l3_kb = BTreeMap::new();
    #[allow(clippy::type_complexity)]
    let mut caches: Vec<(u8, usize, Vec<(u16, u64)>)> = Vec::new();
    let mut nodes: Vec<(u32, Vec<(u16, u64)>)> = Vec::new();
    let mut packages: Vec<Vec<(u16, u64)>> = Vec::new();
    let mut core_id = 0usize;
    let mut off = 0usize;
    while let (Some(rel), Some(size)) = (read_u32(buf, off), read_u32(buf, off + 4)) {
        let size = size as usize;
        if size < 8 || off + size > buf.len() {
            break;
        }
        let u = &buf[off + 8..off + size];
        match rel {
            // RelationProcessorCore: Flags(1) EfficiencyClass(1) 予約(20) GroupCount(2) GroupMask[]@24
            0 => {
                let eff = u.get(1).copied().unwrap_or(0);
                let count = read_u16(u, 22).unwrap_or(1);
                let mut rank = 0u8;
                for (g, m) in group_masks(u, 24, count) {
                    for n in bits(m) {
                        cpus.insert(
                            (g, n),
                            LogicalCpu { group: g, number: n, core: core_id, smt_rank: rank, efficiency: eff, l2: None, l3: None, node: 0, package: 0 },
                        );
                        rank += 1;
                    }
                }
                core_id += 1;
            }
            // RelationNumaNode: NodeNumber(4) 予約(18) GroupCount(2) GroupMask[]@24
            1 => {
                if let Some(node) = read_u32(u, 0) {
                    nodes.push((node, group_masks(u, 24, read_u16(u, 22).unwrap_or(1))));
                }
            }
            // RelationCache: Level(1) Assoc(1) LineSize(2) CacheSize(4) Type(4) 予約(18) GroupCount(2) GroupMask[]@32
            2 => {
                let level = u.first().copied().unwrap_or(0);
                let kind = read_u32(u, 8).unwrap_or(0);
                // 統合 (0) かデータ (2)。命令 (1)・トレース (3) は見ない
                if (level == 2 || level == 3) && (kind == 0 || kind == 2) {
                    let id = caches.len();
                    if level == 3 {
                        l3_kb.insert(id, read_u32(u, 4).unwrap_or(0) / 1024);
                    }
                    caches.push((level, id, group_masks(u, 32, read_u16(u, 30).unwrap_or(1))));
                }
            }
            // RelationProcessorPackage: Processor と同じ形
            3 => packages.push(group_masks(u, 24, read_u16(u, 22).unwrap_or(1))),
            _ => {}
        }
        off += size;
    }
    for (level, id, masks) in &caches {
        for (g, m) in masks {
            for n in bits(*m) {
                if let Some(c) = cpus.get_mut(&(*g, n)) {
                    if *level == 2 {
                        c.l2 = Some(*id);
                    } else {
                        c.l3 = Some(*id);
                    }
                }
            }
        }
    }
    for (node, masks) in &nodes {
        for (g, m) in masks {
            for n in bits(*m) {
                if let Some(c) = cpus.get_mut(&(*g, n)) {
                    c.node = *node;
                }
            }
        }
    }
    for (i, masks) in packages.iter().enumerate() {
        for (g, m) in masks {
            for n in bits(*m) {
                if let Some(c) = cpus.get_mut(&(*g, n)) {
                    c.package = i;
                }
            }
        }
    }
    let (vendor, brand) = cpuid_info();
    Topology { cpus: cpus.into_values().collect(), l3_kb, vendor, brand }
}

/// この PC の CPU の構成
#[cfg(windows)]
pub fn detect() -> Option<Topology> {
    use windows::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, RelationAll, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX};
    let mut len = 0u32;
    unsafe {
        let _ = GetLogicalProcessorInformationEx(RelationAll, None, &mut len);
        if len == 0 {
            return None;
        }
        // 8 バイト境界にそろえる
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        GetLogicalProcessorInformationEx(RelationAll, Some(buf.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX), &mut len).ok()?;
        let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, len as usize);
        let t = parse_slpi(bytes);
        (!t.cpus.is_empty()).then_some(t)
    }
}
#[cfg(not(windows))]
pub fn detect() -> Option<Topology> {
    None
}

/// このプロセスが今どのグループで、どの CPU に割り当てられているか。ほかから絞られていれば `restricted`
#[cfg(windows)]
fn current_affinity() -> Option<(u16, u64, bool)> {
    use windows::Win32::System::SystemInformation::GROUP_AFFINITY;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, GetThreadGroupAffinity};
    let mut proc_mask = 0usize;
    let mut sys_mask = 0usize;
    unsafe {
        GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask).ok()?;
        // 今いる CPU のグループではなく、スレッドの主グループ (GetProcessAffinityMask・SetProcessAffinityMask が使うもの)
        let mut ga = GROUP_AFFINITY::default();
        if !GetThreadGroupAffinity(GetCurrentThread(), &mut ga).as_bool() {
            return None;
        }
        Some((ga.Group, proc_mask as u64, proc_mask != sys_mask))
    }
}

/// Windows 11 か (スレッドがプロセッサ グループをまたげる。Windows 11 で入った API があるかで見る)
#[cfg(windows)]
fn threads_span_groups() -> bool {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    unsafe {
        GetModuleHandleW(windows::core::w!("kernel32.dll"))
            .map(|m| GetProcAddress(m, windows::core::s!("SetProcessDefaultCpuSetMasks")).is_some())
            .unwrap_or(false)
    }
}

/// CPU セットの一覧 (グループ, 番号) → ID
#[cfg(windows)]
pub fn cpu_set_ids() -> BTreeMap<(u16, u8), u32> {
    use windows::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    let mut len = 0u32;
    let mut out = BTreeMap::new();
    unsafe {
        let _ = GetSystemCpuSetInformation(None, 0, &mut len, None, None);
        if len == 0 {
            return out;
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        if !GetSystemCpuSetInformation(Some(buf.as_mut_ptr() as *mut SYSTEM_CPU_SET_INFORMATION), len, &mut len, None, None).as_bool() {
            return out;
        }
        let b = std::slice::from_raw_parts(buf.as_ptr() as *const u8, len as usize);
        // SYSTEM_CPU_SET_INFORMATION: Size(4) Type(4) Id(4) Group(2) LogicalProcessorIndex(1) ...
        let mut off = 0usize;
        while let Some(size) = read_u32(b, off) {
            let size = size as usize;
            if size < 15 || off + size > b.len() {
                break;
            }
            if read_u32(b, off + 4) == Some(0)
                && let (Some(id), Some(g), Some(n)) = (read_u32(b, off + 8), read_u16(b, off + 12), b.get(off + 14))
            {
                out.insert((g, *n), id);
            }
            off += size;
        }
    }
    out
}

/// このソフトと ffmpeg を、決めた CPU に置く。起動してすぐ (ffmpeg を起動する前) に呼ぶ。結果をログ用の文で返す
#[cfg(windows)]
pub fn place_self(topology: &Topology) -> Vec<String> {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
    let mut log = vec![format!("CPU: {}", topology.summary())];
    let Some((group, current, restricted)) = current_affinity() else {
        log.push("CPU の割り当てを読めないので OS に任せます".into());
        return log;
    };
    if restricted {
        log.push(format!("CPU の割り当てが既に決められている (0x{current:X}) ので、そのままにします"));
        return log;
    }
    let groups: BTreeSet<u16> = topology.cpus.iter().map(|c| c.group).collect();
    // Windows 10 はスレッドが主グループから出られないので、そのグループの中だけで選ぶ
    let scope = if groups.len() > 1 && !threads_span_groups() { Some(group) } else { None };
    let p = match topology.plan(scope) {
        Ok(p) => p,
        Err(why) => {
            log.push(format!("CPU の配置: {why}"));
            return log;
        }
    };
    let ids_by_cpu = cpu_set_ids();
    let ids: Vec<u32> = p.numbers.iter().filter_map(|n| ids_by_cpu.get(&(p.group, *n)).copied()).collect();
    // このソフト自身 (子のプロセスには引き継がれない)
    let self_ok = ids.len() >= 2 && unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), Some(&ids)) }.as_bool();
    // ffmpeg (ジョブ オブジェクトに入れたときに当てはまる)
    let child = crate::recording::job::set_affinity(p.group, p.mask());
    match (self_ok, &child) {
        (true, Ok(())) => log.push(format!("CPU の配置: {}", p.description)),
        _ => {
            log.push(format!("CPU の配置 (一部だけ): {}", p.description));
            if !self_ok {
                log.push("このソフト自身の CPU セットを決められませんでした".into());
            }
            if let Err(e) = child {
                log.push(format!("ffmpeg の CPU の割り当てを決められませんでした ({e})"));
            }
        }
    }
    log
}
#[cfg(not(windows))]
pub fn place_self(_: &Topology) -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 試験用の構成を作る
    struct Builder {
        t: Topology,
        core: usize,
        next: u8,
    }

    impl Builder {
        fn new(vendor: Vendor) -> Builder {
            Builder { t: Topology { vendor: Some(vendor), ..Default::default() }, core: 0, next: 0 }
        }
        fn l3(mut self, id: usize, mb: u32) -> Self {
            self.t.l3_kb.insert(id, mb * 1024);
            self
        }
        /// `n` 個のコアを足す (`smt` なら 2 スレッドずつ)。`l2_group` 個ずつ L2 を共有する
        #[allow(clippy::too_many_arguments)]
        fn cores(mut self, n: usize, smt: bool, eff: u8, l3: Option<usize>, l2_group: usize, node: u32, package: usize) -> Self {
            for i in 0..n {
                // 組の先頭のコアの番号を L2 の番号にする
                let l2 = 1000 + self.core - (i % l2_group.max(1));
                for r in 0..if smt { 2 } else { 1 } {
                    self.t.cpus.push(LogicalCpu {
                        group: 0,
                        number: self.next,
                        core: self.core,
                        smt_rank: r,
                        efficiency: eff,
                        l2: Some(l2),
                        l3,
                        node,
                        package,
                    });
                    self.next += 1;
                }
                self.core += 1;
            }
            self
        }
        fn brand(mut self, brand: &str) -> Self {
            self.t.brand = brand.into();
            self
        }
        fn build(self) -> Topology {
            self.t
        }
    }

    fn plan(t: &Topology) -> Placement {
        t.plan(Some(0)).unwrap_or_else(|e| panic!("{e}"))
    }

    /// i9-14900K: P コア 8 (HT) + E コア 16、L3 1 つ → E コア全部 + P コアの HT の仮想スレッド
    #[test]
    fn intel_raptor_lake_uses_e_cores_and_p_core_ht_siblings() {
        let t = Builder::new(Vendor::Intel).l3(0, 36).cores(8, true, 1, Some(0), 1, 0, 0).cores(16, false, 0, Some(0), 4, 0, 0).build();
        let p = plan(&t);
        let mut expected: Vec<u8> = (1..16).step_by(2).collect();
        expected.extend(16..32);
        assert_eq!(p.numbers, expected);
        assert_eq!(p.mask(), 0xFFFF_AAAA);
        assert!(p.description.starts_with("E コア・16 コア・速いコアの HT の仮想スレッド 8 個"), "{}", p.description);
    }

    /// Core Ultra 9 285K: P コア 8 (HT なし) + E コア 16
    #[test]
    fn intel_arrow_lake() {
        let t = Builder::new(Vendor::Intel)
            .brand("Intel(R) Core(TM) Ultra 9 285K")
            .l3(0, 36)
            .cores(8, false, 1, Some(0), 1, 0, 0)
            .cores(16, false, 0, Some(0), 4, 0, 0)
            .build();
        // P コアに HT が無いので E コアだけ (Core Ultra の E コアは速い)
        assert_eq!(plan(&t).numbers, (8..24).collect::<Vec<u8>>());
    }

    /// HT を切った i9-14900K: E コアだけでは測定で間に合わなかったので OS に任せる
    #[test]
    fn raptor_lake_without_ht_is_left_to_os() {
        let t = Builder::new(Vendor::Intel)
            .brand("Intel(R) Core(TM) i9-14900K")
            .l3(0, 36)
            .cores(8, false, 1, Some(0), 1, 0, 0)
            .cores(16, false, 0, Some(0), 4, 0, 0)
            .build();
        assert!(t.plan(Some(0)).is_err());
    }

    /// Ryzen 5 3600 (Zen 2): CCX 2 つ (各 3 コア、L3 16MB) → 2 つ目の CCX の論理 CPU 全部 (物理スレッドだけでは 3 個しかない)
    #[test]
    fn zen2_two_ccx_uses_all_threads_of_second_ccx() {
        let t = Builder::new(Vendor::Amd).l3(0, 16).l3(1, 16).cores(3, true, 0, Some(0), 1, 0, 0).cores(3, true, 0, Some(1), 1, 0, 0).build();
        let p = plan(&t);
        assert_eq!(p.numbers, vec![6, 7, 8, 9, 10, 11]);
        assert!(p.description.contains("CCD/CCX"), "{}", p.description);
        assert!(p.description.contains("論理 CPU 6 個"), "{}", p.description);
    }

    /// Ryzen 3 3100: CCX 2 つ (各 2 コア) → 少なすぎるので OS に任せる
    #[test]
    fn tiny_ccx_is_left_to_os() {
        let t = Builder::new(Vendor::Amd).l3(0, 8).l3(1, 8).cores(2, true, 0, Some(0), 1, 0, 0).cores(2, true, 0, Some(1), 1, 0, 0).build();
        assert!(t.plan(Some(0)).is_err());
    }

    /// Core Ultra 7 155H: P 6 (HT) + E 8 (L3 あり) + LP E 2 (L3 なし、効率の段階がいちばん低い) → LP E ではなく E コア
    #[test]
    fn intel_meteor_lake_prefers_e_cores_over_lpe() {
        let t = Builder::new(Vendor::Intel)
            .l3(0, 24)
            .cores(6, true, 2, Some(0), 1, 0, 0)
            .cores(8, false, 1, Some(0), 4, 0, 0)
            .cores(2, false, 0, None, 2, 0, 0)
            .build();
        let p = plan(&t);
        let mut expected: Vec<u8> = (1..12).step_by(2).collect();
        expected.extend(12..20);
        assert_eq!(p.numbers, expected, "LP E コアは使わない");
        assert!(p.description.starts_with("E コア"), "{}", p.description);
    }

    /// Lunar Lake: P 4 (HT なし) + LP E 4 (L2 を共有、L3 なし) → LP E コアだけでは足りないので OS に任せる
    #[test]
    fn intel_lunar_lake_is_left_to_os() {
        let t = Builder::new(Vendor::Intel).l3(0, 12).cores(4, false, 1, Some(0), 1, 0, 0).cores(4, false, 0, None, 4, 0, 0).build();
        // LP E コア 4 個だけでは 4K の転送が間に合わないので OS に任せる
        assert!(t.plan(Some(0)).is_err());
    }

    /// Ryzen 9 7950X3D: CCD0 が 3D V-Cache (96 MB)、CCD1 が 32 MB → CCD1 の物理スレッド
    #[test]
    fn amd_x3d_avoids_vcache_ccd() {
        let t = Builder::new(Vendor::Amd).l3(0, 96).l3(1, 32).cores(8, true, 0, Some(0), 1, 0, 0).cores(8, true, 0, Some(1), 1, 0, 0).build();
        let p = plan(&t);
        assert_eq!(p.numbers, vec![16, 18, 20, 22, 24, 26, 28, 30]);
        assert!(p.description.contains("3D V-Cache の無い側"), "{}", p.description);
        assert!(p.description.contains("物理スレッド 8 個"), "{}", p.description);
    }

    /// 9950X3D のように後ろの CCD に V-Cache があっても、V-Cache の無い CCD を選ぶ
    #[test]
    fn amd_x3d_on_second_ccd() {
        let t = Builder::new(Vendor::Amd).l3(0, 32).l3(1, 96).cores(8, true, 0, Some(0), 1, 0, 0).cores(8, true, 0, Some(1), 1, 0, 0).build();
        assert_eq!(plan(&t).numbers, vec![0, 2, 4, 6, 8, 10, 12, 14]);
    }

    /// Ryzen 9 9950X: 同じ CCD 2 つ → CPU 0 の無い 2 つ目
    #[test]
    fn amd_dual_ccd_uses_second() {
        let t = Builder::new(Vendor::Amd).l3(0, 32).l3(1, 32).cores(8, true, 0, Some(0), 1, 0, 0).cores(8, true, 0, Some(1), 1, 0, 0).build();
        let p = plan(&t);
        assert_eq!(p.numbers[0], 16);
        assert!(p.description.starts_with("2 つ目以降の CCD"), "{}", p.description);
    }

    /// Ryzen AI 9 HX 370: Zen5 4 (L3 16 MB、速い) + Zen5c 8 (L3 8 MB、効率の段階が低い) → Zen5c
    #[test]
    fn amd_strix_point_uses_zen5c() {
        let t = Builder::new(Vendor::Amd).l3(0, 16).l3(1, 8).cores(4, true, 1, Some(0), 1, 0, 0).cores(8, true, 0, Some(1), 1, 0, 0).build();
        let p = plan(&t);
        assert_eq!(p.numbers, vec![8, 10, 12, 14, 16, 18, 20, 22]);
        assert!(p.description.starts_with("効率重視のコア"), "{}", p.description);
    }

    /// Ryzen 7 7800X3D: CCD 1 つ → 仮想スレッドだけ
    #[test]
    fn single_ccd_uses_smt_siblings() {
        let t = Builder::new(Vendor::Amd).l3(0, 96).cores(8, true, 0, Some(0), 1, 0, 0).build();
        let p = plan(&t);
        assert_eq!(p.numbers, vec![1, 3, 5, 7, 9, 11, 13, 15]);
        assert!(p.description.contains("SMT の仮想スレッド"), "{}", p.description);
    }

    /// i5-9600K: 6 コア 6 スレッド、L3 1 つ → 分けられないので OS に任せる
    #[test]
    fn no_smt_single_domain_is_left_to_os() {
        let t = Builder::new(Vendor::Intel).l3(0, 9).cores(6, false, 0, Some(0), 1, 0, 0).build();
        assert!(t.plan(Some(0)).is_err());
    }

    /// 2 ソケットの Xeon: ノード 1 (CPU 0 の無い側) の物理スレッド
    #[test]
    fn dual_socket_uses_other_node() {
        let t = Builder::new(Vendor::Intel).l3(0, 30).l3(1, 30).cores(8, true, 0, Some(0), 1, 0, 0).cores(8, true, 0, Some(1), 1, 1, 1).build();
        let p = plan(&t);
        assert_eq!(p.numbers, vec![16, 18, 20, 22, 24, 26, 28, 30]);
        assert!(p.description.starts_with("別のソケット"), "{}", p.description);
    }

    /// 2 ソケット・論理 CPU 128 (ソケットごとにグループが分かれる): 全部のグループから選べば別のソケット、
    /// 主グループの中だけ (Windows 10) なら HT の仮想スレッド
    #[test]
    fn dual_socket_in_two_processor_groups() {
        let mut t = Builder::new(Vendor::Intel).l3(0, 60).l3(1, 60).cores(32, true, 0, Some(0), 1, 0, 0).build();
        // 2 つ目のソケットはグループ 1 の 0〜63
        let mut b2 = Builder::new(Vendor::Intel).cores(32, true, 0, Some(1), 1, 1, 1);
        for c in &mut b2.t.cpus {
            c.group = 1;
            c.core += 1000;
        }
        t.cpus.extend(b2.t.cpus);
        let p = t.plan(None).unwrap();
        assert_eq!(p.group, 1);
        assert_eq!(p.numbers.len(), 32);
        assert!(p.description.starts_with("別のソケット"), "{}", p.description);
        assert!(p.description.contains("グループ 1 の論理 CPU"), "{}", p.description);
        let q = t.plan(Some(0)).unwrap();
        assert_eq!(q.group, 0);
        assert!(q.numbers.iter().all(|n| n % 2 == 1), "仮想スレッドだけ: {:?}", q.numbers);
    }

    #[test]
    fn mask_and_text() {
        let p = Placement { group: 0, numbers: vec![28, 29, 30, 31], description: String::new() };
        assert_eq!(p.mask(), 0xF000_0000);
        assert_eq!(numbers_text(&[28, 29, 30, 31]), "28〜31");
        assert_eq!(numbers_text(&[16, 18]), "16, 18");
    }

    /// この PC の実際の構成を読んで、置き場所を決められる (中身は PC による)
    #[cfg(windows)]
    #[test]
    fn detects_this_pc() {
        let t = detect().expect("GetLogicalProcessorInformationEx");
        assert!(!t.cpus.is_empty());
        assert!(t.cpus.iter().all(|c| c.l2.is_some()), "every core has an L2");
        eprintln!("{}", t.summary());
        match t.plan(None) {
            Ok(p) => eprintln!("{}", p.description),
            Err(e) => eprintln!("{e}"),
        }
    }
}
