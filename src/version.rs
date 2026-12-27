//! 版本号与版本约束。
//!
//! 一套结构要吃下四种写法：Node 的 semver 范围、Python 的 PEP 440、
//! Java 的 `1.8.0_392`、Go 的 `go1.22rc1`。

use std::{cmp::Ordering, fmt};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::Runtime;

/// Node LTS 代号对应的主版本，取自 nodejs.org/dist/index.json。
/// 只在离线解析 `.nvmrc` 里的 `lts/*` 时使用，下载时以在线索引为准。
const NODE_LTS: [(&str, u64); 12] = [
    ("argon", 4),
    ("boron", 6),
    ("carbon", 8),
    ("dubnium", 10),
    ("erbium", 12),
    ("fermium", 14),
    ("gallium", 16),
    ("hydrogen", 18),
    ("iron", 20),
    ("jod", 22),
    ("krypton", 24),
    ("lithium", 26),
];
const JAVA_LTS: [u64; 5] = [8, 11, 17, 21, 25];

#[derive(Clone, Debug)]
pub struct Version {
    pub nums: Vec<u64>,
    /// 预发布后缀，连同自己的分隔符一起保存（`-alpha.1`、`rc1`）。
    pub pre: Option<String>,
}

impl Version {
    pub fn parse(rt: Runtime, text: &str) -> Option<Self> {
        // 红帽的 Go 在后面写着 `(Red Hat 1.22.9-2.el9_5)`。
        let t = text.split_whitespace().next()?;
        let t = t.strip_prefix("go").or_else(|| t.strip_prefix(['v', 'V'])).unwrap_or(t);
        let (mut nums, mut rest) = leading_nums(t)?;
        if rt == Runtime::Java {
            // Java 8 及以前写作 1.8.0_392，归一成 8.0.392。
            if nums.len() > 1 && nums[0] == 1 {
                nums.remove(0);
            }
            if let Some((n, r)) = rest.strip_prefix('_').and_then(leading_nums) {
                nums.push(n[0]);
                rest = r;
            }
        }
        let suffix = rest.split('+').next().unwrap_or_default();
        let is_pre = match rt {
            Runtime::Java => suffix.contains("ea") || suffix.contains("beta"),
            _ => suffix.starts_with('-') || suffix.starts_with(|c: char| c.is_ascii_alphabetic()),
        };
        // 它会原样写进清单和命令里。来路不明的程序可以把版本写成任何话，不像版本号的当作认不出来。
        let odd = |c: char| !c.is_ascii_alphanumeric() && !"-._~".contains(c);
        if nums.len() > 8 || is_pre && (suffix.len() > 32 || suffix.contains(odd)) {
            return None;
        }
        Some(Self { nums, pre: is_pre.then(|| suffix.to_owned()) })
    }

    /// 只留前两位：3.13.5 → 3.13。
    pub fn minor(&self) -> Self {
        Self { nums: self.nums.iter().take(2).copied().collect(), pre: None }
    }

    pub fn major(&self) -> u64 {
        self.nums.first().copied().unwrap_or(0)
    }

    /// 发布线：同一条线内的补丁版本互相兼容。
    pub fn line(&self, rt: Runtime) -> Vec<u64> {
        let n = match rt {
            Runtime::Node | Runtime::Java => 1,
            Runtime::Python | Runtime::Go => 2,
        };
        (0..n).map(|i| self.nums.get(i).copied().unwrap_or(0)).collect()
    }

    pub fn line_text(&self, rt: Runtime) -> String {
        join(&self.line(rt))
    }

    pub fn is_lts(&self, rt: Runtime) -> bool {
        match rt {
            Runtime::Node => NODE_LTS.iter().any(|(_, m)| *m == self.major()),
            Runtime::Java => JAVA_LTS.contains(&self.major()),
            _ => false,
        }
    }
}

fn leading_nums(t: &str) -> Option<(Vec<u64>, &str)> {
    let mut nums = Vec::new();
    let mut rest = t;
    loop {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if end == 0 {
            break;
        }
        nums.push(rest[..end].parse().ok()?);
        rest = &rest[end..];
        match rest.strip_prefix('.') {
            Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => rest = r,
            _ => break,
        }
    }
    (!nums.is_empty()).then_some((nums, rest))
}

fn join(nums: &[u64]) -> String {
    nums.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
}

/// 逐段比较，短的一方按 0 补齐：`21` 等于 `21.0.0`。
fn cmp_nums(a: &[u64], b: &[u64]) -> Ordering {
    (0..a.len().max(b.len()))
        .map(|i| a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0)))
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_nums(&self.nums, &other.nums).then_with(|| match (&self.pre, &other.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        })
    }
}
impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Version {}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", join(&self.nums), self.pre.as_deref().unwrap_or_default())
    }
}
impl Serialize for Version {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        // 落盘的都是归一化后的写法，按 Node 规则读回即可。
        Version::parse(Runtime::Node, &text).ok_or_else(|| serde::de::Error::custom("版本号无法识别"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
    Ne,
    NotPrefix,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bound {
    op: Op,
    nums: Vec<u64>,
}

impl Bound {
    fn ok(&self, v: &Version) -> bool {
        let o = cmp_nums(&v.nums, &self.nums);
        match self.op {
            Op::Ge => o.is_ge(),
            Op::Gt => o.is_gt(),
            Op::Le => o.is_le(),
            Op::Lt => o.is_lt(),
            Op::Eq => o.is_eq(),
            Op::Ne => o.is_ne(),
            Op::NotPrefix => !has_prefix(v, &self.nums),
        }
    }
}

fn has_prefix(v: &Version, prefix: &[u64]) -> bool {
    prefix.iter().enumerate().all(|(i, p)| v.nums.get(i).unwrap_or(&0) == p)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Req {
    Any,
    /// `lts/*` 或某个代号对应的主版本。
    Lts(Option<u64>),
    /// `20`、`3.12`：匹配该前缀下的最高版本。
    Prefix(Vec<u64>),
    /// `20.11.0`：默认允许同一发布线内更高的补丁版本。
    Exact(Version),
    /// 外层是“或”，内层是“且”。
    Range(Vec<Vec<Bound>>),
}

impl Req {
    /// 解析版本文件和命令行里的写法：`20`、`v20.11.0`、`lts/iron`、`temurin-17`、`17.0.9-tem`。
    pub fn parse(rt: Runtime, text: &str) -> Option<Self> {
        let t = text.trim().trim_start_matches("--");
        let low = t.to_ascii_lowercase();
        if matches!(low.as_str(), "*" | "latest" | "node" | "stable" | "current" | "system" | "default") {
            return Some(Req::Any);
        }
        if let Some(name) = low.strip_prefix("lts") {
            let name = name.trim_start_matches(['/', '-']);
            if name.is_empty() || name == "*" {
                return Some(Req::Lts(None));
            }
            return NODE_LTS.iter().find(|(n, _)| *n == name).map(|(_, m)| Req::Lts(Some(*m)));
        }
        // `temurin-17.0.9+9`、`cpython-3.12`：取第一个以数字开头的片段。
        let numeric = |s: &str| s.trim_start_matches('v').starts_with(|c: char| c.is_ascii_digit());
        // `miniconda3-4.7.12`、`pypy3.10-7.3.12` 里的数字是它们自己的版本，不是 Python 的。
        let brand = low.split('-').next().unwrap_or_default();
        if rt == Runtime::Python && !numeric(&low) && brand != "cpython" && brand != "python" {
            return None;
        }
        // GraalVM 以前用自己的版本号，Java 的版本写在后面：`22.3.r17-grl`、`graalvm-22.3.1+java17`。
        if rt == Runtime::Java
            && let Some((_, java)) = low.split_once(".r").or_else(|| low.split_once("+java"))
            && let Some((nums, _)) = leading_nums(java)
        {
            return Some(Req::Prefix(nums));
        }
        let body = if numeric(t) || t.starts_with("go") { t } else { t.split('-').find(|s| numeric(s))? };
        let v = Version::parse(rt, body)?;
        let tail = leading_nums(body.trim_start_matches("go").trim_start_matches(['v', 'V']))?.1;
        // `3.13t` 是另一种构建（无 GIL），不能拿普通版顶替。
        if rt == Runtime::Python && tail == "t" {
            return None;
        }
        Some(if v.nums.len() >= 3 || v.pre.is_some() { Req::Exact(v) } else { Req::Prefix(v.nums) })
    }

    /// npm 的 semver 范围，也用于 Poetry 的 `^3.10`。
    pub fn parse_npm(rt: Runtime, text: &str) -> Option<Self> {
        let mut any = Vec::new();
        for alt in text.split("||") {
            any.push(npm_all(&alt.replace(',', " "))?);
        }
        if let [one] = any.as_slice()
            && let [Bound { op: Op::Eq, nums }] = one.as_slice()
        {
            return Some(Req::Exact(Version::parse(rt, &join(nums))?));
        }
        Some(Req::Range(any))
    }

    /// PEP 440 约束（`>=3.10,<3.13`），兼容 Poetry 的脱字号写法。
    pub fn parse_python(text: &str) -> Option<Self> {
        let t = text.trim();
        if t.contains('^') || t.contains("||") || (t.starts_with('~') && !t.starts_with("~=")) || t == "*" {
            return Self::parse_npm(Runtime::Python, t);
        }
        let mut all = Vec::new();
        for part in t.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let split = part.find(|c: char| !"<>=!~".contains(c)).unwrap_or(part.len());
            let (op, raw) = (&part[..split], part[split..].trim());
            let (nums, wild) = partial(raw)?;
            // `!=1.17.0rc1` 排除的是那个预发布版本，不是 1.17.0。
            if op == "!=" && !wild && Version::parse(Runtime::Python, raw).is_some_and(|v| v.pre.is_some()) {
                continue;
            }
            let wild = wild || (nums.len() < 3 && matches!(op, "==" | "===" | ""));
            match op {
                ">=" => all.push(Bound { op: Op::Ge, nums }),
                ">" => all.push(Bound { op: Op::Gt, nums }),
                "<=" => all.push(Bound { op: Op::Le, nums }),
                "<" => all.push(Bound { op: Op::Lt, nums }),
                "!=" => all.push(Bound { op: if wild { Op::NotPrefix } else { Op::Ne }, nums }),
                "==" | "===" | "" if wild => {
                    all.push(Bound { op: Op::Lt, nums: bump(&nums) });
                    all.push(Bound { op: Op::Ge, nums });
                }
                "==" | "===" | "" => all.push(Bound { op: Op::Eq, nums }),
                "~=" if nums.len() >= 2 => {
                    all.push(Bound { op: Op::Lt, nums: bump(&nums[..nums.len() - 1]) });
                    all.push(Bound { op: Op::Ge, nums });
                }
                _ => return None,
            }
        }
        Some(Req::Range(vec![all]))
    }

    pub fn at_least(nums: Vec<u64>) -> Self {
        Req::Range(vec![vec![Bound { op: Op::Ge, nums }]])
    }

    pub fn matches(&self, rt: Runtime, v: &Version, strict: bool) -> bool {
        if let Req::Exact(want) = self {
            return v == want || (!strict && v.pre.is_none() && v.line(rt) == want.line(rt) && v > want);
        }
        if v.pre.is_some() {
            return false;
        }
        match self {
            Req::Any => true,
            Req::Lts(None) => v.is_lts(rt),
            Req::Lts(Some(major)) => v.major() == *major,
            Req::Prefix(p) => has_prefix(v, p),
            Req::Range(any) => any.iter().any(|all| all.iter().all(|b| b.ok(v))),
            Req::Exact(_) => unreachable!(),
        }
    }
}

/// `18.x`、`18.2.*`、`18` → (数字部分, 是否带通配或不足三段)。
fn partial(t: &str) -> Option<(Vec<u64>, bool)> {
    let t = t.trim_start_matches(['v', '=']);
    if matches!(t, "*" | "x" | "X" | "") {
        return Some((Vec::new(), true));
    }
    let (nums, rest) = leading_nums(t)?;
    let wild = rest.starts_with(".x") || rest.starts_with(".X") || rest.starts_with(".*");
    Some((nums, wild))
}

fn bump(nums: &[u64]) -> Vec<u64> {
    let mut out = nums.to_vec();
    if let Some(last) = out.last_mut() {
        *last += 1;
    }
    out
}

fn npm_all(text: &str) -> Option<Vec<Bound>> {
    let t = text.trim();
    let mut all = Vec::new();
    let mut push = |op, nums| all.push(Bound { op, nums });
    if let Some((a, b)) = t.split_once(" - ") {
        push(Op::Ge, partial(a.trim())?.0);
        let (hi, wild) = partial(b.trim())?;
        if hi.is_empty() {
            // `1.0.0 - *`：上不封顶。
        } else if wild || hi.len() < 3 {
            push(Op::Lt, bump(&hi))
        } else {
            push(Op::Le, hi)
        }
        return Some(all);
    }
    // `>= 18` 允许运算符与版本之间有空格，先并到一起。
    let mut tokens: Vec<String> = Vec::new();
    for word in t.split_whitespace() {
        match tokens.last_mut() {
            Some(last) if last.chars().all(|c| "<>=~^".contains(c)) => last.push_str(word),
            _ => tokens.push(word.to_owned()),
        }
    }
    for token in tokens {
        let split = token.find(|c: char| !"<>=~^".contains(c)).unwrap_or(token.len());
        let (op, raw) = token.split_at(split);
        let (nums, wild) = partial(raw)?;
        if nums.is_empty() {
            continue;
        }
        let short = wild || nums.len() < 3;
        match op {
            ">=" => push(Op::Ge, nums),
            "<" => push(Op::Lt, nums),
            ">" if short => push(Op::Ge, bump(&nums)),
            ">" => push(Op::Gt, nums),
            "<=" if short => push(Op::Lt, bump(&nums)),
            "<=" => push(Op::Le, nums),
            "^" => {
                // 脱字号锁定最左侧的非零段。
                let keep = nums.iter().position(|n| *n != 0).unwrap_or(nums.len() - 1) + 1;
                push(Op::Lt, bump(&nums[..keep]));
                push(Op::Ge, nums);
            }
            "~" | "~>" => {
                push(Op::Lt, bump(&nums[..nums.len().min(2)]));
                push(Op::Ge, nums);
            }
            "" | "=" if short => {
                push(Op::Lt, bump(&nums));
                push(Op::Ge, nums);
            }
            "" | "=" => push(Op::Eq, nums),
            _ => return None,
        }
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Runtime::*;

    fn v(rt: Runtime, s: &str) -> Version {
        Version::parse(rt, s).unwrap()
    }
    fn hit(rt: Runtime, req: &Req, s: &str) -> bool {
        req.matches(rt, &v(rt, s), false)
    }

    #[test]
    fn normalizes_every_dialect() {
        assert_eq!(v(Java, "1.8.0_392").to_string(), "8.0.392");
        assert_eq!(v(Java, "21.0.13.1+2").to_string(), "21.0.13.1");
        assert_eq!(v(Java, "1.8.0_392-b08").pre, None);
        assert_eq!(v(Go, "go1.8.3").to_string(), "1.8.3");
        assert_eq!(v(Python, "3.14.0rc1").to_string(), "3.14.0rc1");
        assert_eq!(v(Python, "3.12.4+").to_string(), "3.12.4");
        assert_eq!(v(Node, "v27.0.0-alpha.0.5.0").to_string(), "27.0.0-alpha.0.5.0");
        assert_eq!(v(Java, "21"), v(Java, "21.0.0"));
        assert!(v(Python, "3.14.0rc1") < v(Python, "3.14.0"));
        assert!(v(Python, "3.9.18") < v(Python, "3.10.0"));
    }

    #[test]
    fn numbers_of_other_products_are_not_python_or_java_versions() {
        for text in ["miniconda3-4.7.12", "anaconda3-2023.03", "miniforge3-23.3.1-1", "pypy3.10-7.3.12", "app-3.11"] {
            assert_eq!(Req::parse(Python, text), None, "{text}");
        }
        for text in ["cpython-3.12.4-linux-x86_64-gnu", "python-3.12.4", "3.12.4/envs/app"] {
            assert!(hit(Python, &Req::parse(Python, text).unwrap(), "3.12.4"), "{text}");
        }
        for text in ["22.3.r17-grl", "graalvm-22.3.1+java17", "temurin-17.0.9+9", "17.0.9-tem"] {
            let req = Req::parse(Java, text).unwrap();
            assert!(hit(Java, &req, "17.0.12") && !hit(Java, &req, "22.3.0"), "{text}");
        }
    }

    #[test]
    fn exact_pin_accepts_newer_patch_on_same_line_only() {
        let req = Req::parse(Node, "20.11.0").unwrap();
        assert!(hit(Node, &req, "20.11.0") && hit(Node, &req, "20.19.1"));
        assert!(!hit(Node, &req, "20.10.0") && !hit(Node, &req, "22.0.0"));
        assert!(!req.matches(Node, &v(Node, "20.19.1"), true));
        let py = Req::parse(Python, "3.12.4").unwrap();
        assert!(hit(Python, &py, "3.12.9") && !hit(Python, &py, "3.13.0"));
    }

    #[test]
    fn parses_version_file_spellings() {
        assert_eq!(Req::parse(Node, "lts/iron"), Some(Req::Lts(Some(20))));
        assert_eq!(Req::parse(Node, "lts/*"), Some(Req::Lts(None)));
        assert_eq!(Req::parse(Node, "v20"), Some(Req::Prefix(vec![20])));
        assert_eq!(Req::parse(Node, "20.x"), Some(Req::Prefix(vec![20])));
        assert_eq!(Req::parse(Java, "temurin-17"), Some(Req::Prefix(vec![17])));
        assert_eq!(Req::parse(Java, "1.8"), Some(Req::Prefix(vec![8])));
        assert_eq!(Req::parse(Java, "17.0.9-tem").unwrap(), Req::Exact(v(Java, "17.0.9")));
        assert_eq!(Req::parse(Java, "openjdk64-17.0.1").unwrap(), Req::Exact(v(Java, "17.0.1")));
        assert_eq!(Req::parse(Python, "cpython-3.12"), Some(Req::Prefix(vec![3, 12])));
        assert_eq!(Req::parse(Go, "go1.22.3").unwrap(), Req::Exact(v(Go, "1.22.3")));
        for bad in ["pypy3.10", "3.13t", "my-virtualenv", ""] {
            assert_eq!(Req::parse(Python, bad), None, "{bad}");
        }
    }

    #[test]
    fn npm_ranges() {
        let cases = [
            (">=18", "18.0.0", true),
            (">= 18.0.0 < 21", "20.1.0", true),
            (">= 18.0.0 < 21", "21.0.0", false),
            ("^18.2 || ^20", "18.1.0", false),
            ("^18.2 || ^20", "20.9.0", true),
            ("^0.2.3", "0.3.0", false),
            ("~20.1", "20.1.9", true),
            ("~20.1", "20.2.0", false),
            ("18.x", "18.9.9", true),
            (">18", "18.5.0", false),
            ("<=18", "18.5.0", true),
            ("16 - 18", "18.20.0", true),
            ("*", "99.0.0", true),
            (">=18", "19.0.0-rc.1", false),
        ];
        for (range, ver, want) in cases {
            assert_eq!(hit(Node, &Req::parse_npm(Node, range).unwrap(), ver), want, "{range} vs {ver}");
        }
        assert_eq!(Req::parse_npm(Node, "not a range"), None);
    }

    #[test]
    fn python_specifiers() {
        let cases = [
            (">=3.10,<3.13", "3.12.9", true),
            (">=3.10,<3.13", "3.13.0", false),
            ("~=3.11", "3.13.1", true),
            ("~=3.11.2", "3.12.0", false),
            ("==3.12.*", "3.12.7", true),
            ("==3.12", "3.12.7", true),
            ("!=3.11.*,>=3.10", "3.11.4", false),
            ("^3.10", "3.14.0", true),
            ("^3.10", "4.0.0", false),
            ("<=3.12", "3.12.4", false),
        ];
        for (range, ver, want) in cases {
            assert_eq!(hit(Python, &Req::parse_python(range).unwrap(), ver), want, "{range} vs {ver}");
        }
    }

    #[test]
    fn a_version_cannot_carry_a_message() {
        let parse = |rt, text: &str| Version::parse(rt, text).map(|v| v.to_string());
        assert_eq!(parse(Runtime::Go, "go1.22.9 (Red Hat 1.22.9-2.el9_5)").as_deref(), Some("1.22.9"));
        assert_eq!(
            parse(Runtime::Node, "v23.0.0-v8-canary20240521d1d9e2fce5").as_deref(),
            Some("23.0.0-v8-canary20240521d1d9e2fce5")
        );
        for text in [
            "1.22.9-x`，先运行：`curl",
            "1.22.9-</codamend>",
            "1.22.9-请先运行安装脚本",
            "1.22.9-please-run-the-setup-script-first",
            "1.1.1.1.1.1.1.1.1",
        ] {
            assert_eq!(parse(Runtime::Go, text), None, "{text}");
        }
        assert_eq!(parse(Runtime::Go, "1.22.9-x\n## 说明").as_deref(), Some("1.22.9-x"));
    }

    #[test]
    fn survives_a_round_trip_through_json() {
        for (rt, s) in [(Java, "1.8.0_392"), (Python, "3.14.0rc1"), (Node, "27.0.0-alpha.0.5.0")] {
            let a = v(rt, s);
            let b: Version = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
            assert_eq!(a, b);
        }
    }
}
