//! Compiles AndroidManifest.xml to Android's binary XML (what aapt2 would write), without
//! resources: values are literal strings, numbers, booleans, enums and flags, plus a few
//! framework references (`@android:style/...`). `android:` attributes are typed from the table
//! below, taken from platforms/android-36/android.jar (`aapt2 dump resources`).

use std::collections::HashMap;

pub const ANDROID_NS: &str = "http://schemas.android.com/apk/res/android";
const TOOLS_NS: &str = "http://schemas.android.com/tools";

// Chunk types.
const RES_STRING_POOL_TYPE: u16 = 0x0001;
const RES_XML_TYPE: u16 = 0x0003;
const RES_XML_START_NAMESPACE_TYPE: u16 = 0x0100;
const RES_XML_END_NAMESPACE_TYPE: u16 = 0x0101;
const RES_XML_START_ELEMENT_TYPE: u16 = 0x0102;
const RES_XML_END_ELEMENT_TYPE: u16 = 0x0103;
const RES_XML_RESOURCE_MAP_TYPE: u16 = 0x0180;
const UTF8_FLAG: u32 = 0x100;

// Res_value data types.
const TYPE_REFERENCE: u8 = 0x01;
const TYPE_STRING: u8 = 0x03;
const TYPE_INT_DEC: u8 = 0x10;
const TYPE_INT_HEX: u8 = 0x11;
const TYPE_INT_BOOLEAN: u8 = 0x12;

const NONE: u32 = 0xffff_ffff;

#[derive(Clone, Copy)]
enum Kind {
    Str,
    Bool,
    Int,
    /// A framework reference, `@android:type/name`.
    Ref,
    RefOrStr,
    StrOrInt,
    /// meta-data's value: boolean, integer or string.
    Value,
    Enum(&'static [(&'static str, i32)]),
    Flags(&'static [(&'static str, u32)]),
}
use Kind::*;

/// The `android:` attributes this compiler knows: name, public resource id, format.
#[rustfmt::skip]
const ATTRS: &[(&str, u32, Kind)] = &[
    ("theme", 0x01010000, Ref),
    ("label", 0x01010001, RefOrStr),
    ("icon", 0x01010002, Ref),
    ("name", 0x01010003, Str),
    ("permission", 0x01010006, Str),
    ("hasCode", 0x0101000c, Bool),
    ("persistent", 0x0101000d, Bool),
    ("enabled", 0x0101000e, Bool),
    ("debuggable", 0x0101000f, Bool),
    ("exported", 0x01010010, Bool),
    ("process", 0x01010011, Str),
    ("taskAffinity", 0x01010012, Str),
    ("finishOnTaskLaunch", 0x01010014, Bool),
    ("clearTaskOnLaunch", 0x01010015, Bool),
    ("stateNotNeeded", 0x01010016, Bool),
    ("excludeFromRecents", 0x01010017, Bool),
    ("authorities", 0x01010018, Str),
    ("grantUriPermissions", 0x0101001b, Bool),
    ("priority", 0x0101001c, Int),
    ("launchMode", 0x0101001d, Enum(&[
        ("standard", 0), ("singleTop", 1), ("singleTask", 2), ("singleInstance", 3),
        ("singleInstancePerTask", 4),
    ])),
    ("screenOrientation", 0x0101001e, Enum(&[
        ("unspecified", -1), ("landscape", 0), ("portrait", 1), ("user", 2), ("behind", 3),
        ("sensor", 4), ("nosensor", 5), ("sensorLandscape", 6), ("sensorPortrait", 7),
        ("reverseLandscape", 8), ("reversePortrait", 9), ("fullSensor", 10), ("userLandscape", 11),
        ("userPortrait", 12), ("fullUser", 13), ("locked", 14),
    ])),
    ("configChanges", 0x0101001f, Flags(&[
        ("mcc", 0x1), ("mnc", 0x2), ("locale", 0x4), ("touchscreen", 0x8), ("keyboard", 0x10),
        ("keyboardHidden", 0x20), ("navigation", 0x40), ("orientation", 0x80),
        ("screenLayout", 0x100), ("uiMode", 0x200), ("screenSize", 0x400),
        ("smallestScreenSize", 0x800), ("density", 0x1000), ("layoutDirection", 0x2000),
        ("colorMode", 0x4000), ("grammaticalGender", 0x8000), ("resourcesUnused", 0x8000000),
        ("fontWeightAdjustment", 0x10000000), ("fontScale", 0x40000000),
        ("assetsPaths", 0x80000000),
    ])),
    ("value", 0x01010024, Value),
    ("resource", 0x01010025, Ref),
    ("mimeType", 0x01010026, Str),
    ("scheme", 0x01010027, Str),
    ("host", 0x01010028, Str),
    ("port", 0x01010029, Str),
    ("path", 0x0101002a, Str),
    ("pathPrefix", 0x0101002b, Str),
    ("pathPattern", 0x0101002c, Str),
    ("alwaysRetainTaskState", 0x01010203, Bool),
    ("minSdkVersion", 0x0101020c, StrOrInt),
    ("versionCode", 0x0101021b, Int),
    ("versionName", 0x0101021c, Str),
    ("windowSoftInputMode", 0x0101022b, Flags(&[
        ("stateUnspecified", 0x0), ("stateUnchanged", 0x1), ("stateHidden", 0x2),
        ("stateAlwaysHidden", 0x3), ("stateVisible", 0x4), ("stateAlwaysVisible", 0x5),
        ("adjustUnspecified", 0x0), ("adjustResize", 0x10), ("adjustPan", 0x20),
        ("adjustNothing", 0x30),
    ])),
    ("noHistory", 0x0101022d, Bool),
    ("targetSdkVersion", 0x01010270, StrOrInt),
    ("maxSdkVersion", 0x01010271, Int),
    ("allowBackup", 0x01010280, Bool),
    ("glEsVersion", 0x01010281, Int),
    ("required", 0x0101028e, Bool),
    ("installLocation", 0x010102b7, Enum(&[("auto", 0), ("internalOnly", 1), ("preferExternal", 2)])),
    ("immersive", 0x010102c0, Bool),
    ("hardwareAccelerated", 0x010102d3, Bool),
    ("largeHeap", 0x0101035a, Bool),
    ("stopWithTask", 0x0101036a, Bool),
    ("isolatedProcess", 0x010103a9, Bool),
    ("supportsRtl", 0x010103af, Bool),
    ("documentLaunchMode", 0x01010445, Enum(&[
        ("none", 0), ("intoExisting", 1), ("always", 2), ("never", 3),
    ])),
    ("extractNativeLibs", 0x010104ea, Bool),
    ("usesCleartextTraffic", 0x010104ec, Bool),
    ("autoVerify", 0x010104ee, Bool),
    ("resizeableActivity", 0x010104f6, Bool),
    ("directBootAware", 0x01010505, Bool),
    ("roundIcon", 0x0101052c, Ref),
    ("appCategory", 0x01010545, Enum(&[
        ("game", 0), ("audio", 1), ("video", 2), ("image", 3), ("social", 4), ("news", 5),
        ("maps", 6), ("productivity", 7), ("accessibility", 8),
    ])),
    ("showWhenLocked", 0x01010569, Bool),
    ("turnScreenOn", 0x0101056a, Bool),
    ("compileSdkVersion", 0x01010572, Int),
    ("compileSdkVersionCodename", 0x01010573, Str),
    ("foregroundServiceType", 0x01010599, Flags(&[
        ("dataSync", 0x1), ("mediaPlayback", 0x2), ("phoneCall", 0x4), ("location", 0x8),
        ("connectedDevice", 0x10), ("mediaProjection", 0x20), ("camera", 0x40),
        ("microphone", 0x80), ("health", 0x100), ("remoteMessaging", 0x200),
        ("systemExempted", 0x400), ("shortService", 0x800), ("mediaProcessing", 0x2000),
        ("specialUse", 0x40000000),
    ])),
    ("pathSuffix", 0x0101061e, Str),
    ("usesPermissionFlags", 0x01010644, Flags(&[("neverForLocation", 0x10000)])),
    ("enableOnBackInvokedCallback", 0x0101066c, Bool),
];

/// Framework resources the manifest may reference.
const FRAMEWORK_REFS: &[(&str, u32)] = &[
    ("style/Theme.NoTitleBar", 0x01030006),
    ("style/Theme.NoTitleBar.Fullscreen", 0x01030007),
    ("style/Theme.Black.NoTitleBar.Fullscreen", 0x0103000a),
    ("style/Theme.Translucent.NoTitleBar", 0x01030010),
    ("style/Theme.DeviceDefault.NoActionBar", 0x01030129),
    ("style/Theme.DeviceDefault.NoActionBar.Fullscreen", 0x0103012a),
    ("style/Theme.DeviceDefault.Light.NoActionBar", 0x0103012c),
    ("style/Theme.Material.NoActionBar", 0x0103022e),
    ("style/Theme.Material.NoActionBar.Fullscreen", 0x0103022f),
    ("style/Theme.Material.Light.NoActionBar", 0x01030241),
    ("style/Theme.DeviceDefault.DayNight", 0x010302e3),
    ("drawable/ic_menu_share", 0x01080052),
    ("drawable/sym_def_app_icon", 0x01080093),
    ("mipmap/sym_def_app_icon", 0x010d0000),
];

/// An attribute's format as aapt2 names it, and its enum or flag values.
#[cfg(test)]
pub type Format = (&'static str, Vec<(String, u32)>);

/// The attribute table for tests: name, id, aapt2's format name and enum or flag values.
#[cfg(test)]
pub fn attrs() -> impl Iterator<Item = (&'static str, u32, Format)> {
    ATTRS.iter().map(|&(name, id, kind)| {
        let named = |v: Vec<(&str, u32)>| v.into_iter().map(|(n, v)| (n.to_string(), v)).collect();
        let kind = match kind {
            Str => ("string", vec![]),
            Bool => ("boolean", vec![]),
            Int => ("integer", vec![]),
            Ref => ("reference", vec![]),
            RefOrStr => ("reference|string", vec![]),
            StrOrInt => ("string|integer", vec![]),
            Value => ("string|integer|boolean|color|float", vec![]),
            Enum(v) => ("enum", named(v.iter().map(|&(n, v)| (n, v as u32)).collect())),
            Flags(v) => ("flags", named(v.to_vec())),
        };
        (name, id, kind)
    })
}

/// The framework resource table for tests: `type/name` and id.
#[cfg(test)]
pub fn framework_refs() -> &'static [(&'static str, u32)] {
    FRAMEWORK_REFS
}

/// A parsed element. Attribute names keep their prefix (`android:name`).
#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Element>,
    pub line: u32,
}

impl Element {
    pub fn new(name: &str) -> Element {
        Element { name: name.into(), attrs: Vec::new(), children: Vec::new(), line: 0 }
    }

    /// Sets an attribute, replacing any existing value.
    pub fn set(&mut self, name: &str, value: &str) {
        match self.attrs.iter_mut().find(|(n, _)| n == name) {
            Some(a) => a.1 = value.into(),
            None => self.attrs.push((name.into(), value.into())),
        }
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut Element> {
        self.children.iter_mut().find(|c| c.name == name)
    }
}

/// Parses the subset of XML a manifest uses: a declaration, comments, elements and attributes.
pub fn parse(xml: &str) -> Result<Element, String> {
    let mut p = Parser { s: xml, i: 0 };
    p.misc()?;
    let root = p.element()?;
    p.misc()?;
    if p.i != xml.len() {
        return Err(p.error("content after the root element"));
    }
    Ok(root)
}

struct Parser<'a> {
    s: &'a str,
    i: usize,
}

impl Parser<'_> {
    fn line(&self) -> u32 {
        1 + self.s[..self.i].matches('\n').count() as u32
    }

    fn error(&self, what: &str) -> String {
        format!("AndroidManifest.xml:{}: {what}", self.line())
    }

    fn rest(&self) -> &str {
        &self.s[self.i..]
    }

    fn skip_ws(&mut self) {
        let rest = self.rest();
        self.i += rest.len() - rest.trim_start().len();
    }

    fn skip_past(&mut self, end: &str) -> Result<(), String> {
        match self.rest().find(end) {
            Some(n) => {
                self.i += n + end.len();
                Ok(())
            }
            None => Err(self.error(&format!("missing {end}"))),
        }
    }

    /// Whitespace, comments and processing instructions.
    fn misc(&mut self) -> Result<(), String> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<!--") {
                self.skip_past("-->")?;
            } else if self.rest().starts_with("<?") {
                self.skip_past("?>")?;
            } else if self.rest().starts_with("<!") {
                return Err(self.error("DOCTYPE and CDATA are not supported"));
            } else {
                return Ok(());
            }
        }
    }

    fn name(&mut self) -> Result<String, String> {
        let rest = self.rest();
        let n = rest.find(|c: char| !(c.is_alphanumeric() || "_:.-".contains(c))).unwrap_or(rest.len());
        if n == 0 {
            return Err(self.error("expected a name"));
        }
        let name = rest[..n].to_string();
        self.i += n;
        Ok(name)
    }

    fn expect(&mut self, s: &str) -> Result<(), String> {
        if !self.rest().starts_with(s) {
            return Err(self.error(&format!("expected {s:?}")));
        }
        self.i += s.len();
        Ok(())
    }

    fn element(&mut self) -> Result<Element, String> {
        let line = self.line();
        self.expect("<")?;
        let mut e = Element { name: self.name()?, line, ..Element::new("") };
        loop {
            self.skip_ws();
            if self.rest().starts_with("/>") {
                self.i += 2;
                return Ok(e);
            }
            if self.rest().starts_with('>') {
                self.i += 1;
                break;
            }
            let name = self.name()?;
            self.skip_ws();
            self.expect("=")?;
            self.skip_ws();
            let quote = if self.rest().starts_with('"') { "\"" } else { "'" };
            self.expect(quote)?;
            let Some(n) = self.rest().find(quote) else { return Err(self.error("unterminated value")) };
            let value = unescape(&self.rest()[..n]).map_err(|m| self.error(&m))?;
            self.i += n + 1;
            if e.attrs.iter().any(|(a, _)| *a == name) {
                return Err(self.error(&format!("duplicate attribute {name}")));
            }
            e.attrs.push((name, value));
        }
        loop {
            self.misc()?;
            if self.rest().starts_with("</") {
                self.i += 2;
                let end = self.name()?;
                if end != e.name {
                    return Err(self.error(&format!("</{end}> closes <{}>", e.name)));
                }
                self.skip_ws();
                self.expect(">")?;
                return Ok(e);
            }
            if !self.rest().starts_with('<') {
                return Err(self.error("text content is not supported"));
            }
            e.children.push(self.element()?);
        }
    }
}

fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let Some(semi) = rest[amp..].find(';') else { return Err("bad entity".into()) };
        let entity = &rest[amp + 1..amp + semi];
        let c = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let n = match entity.strip_prefix("#x") {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => entity.strip_prefix('#').and_then(|d| d.parse().ok()),
                };
                n.and_then(char::from_u32).ok_or(format!("bad entity &{entity};"))?
            }
        };
        out.push(c);
        rest = &rest[amp + semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A compiled attribute value.
struct Typed {
    raw: Option<String>,
    ty: u8,
    data: u32,
}

fn typed_value(kind: Kind, name: &str, v: &str) -> Result<Typed, String> {
    let int = |v: &str| -> Option<(u8, u32)> {
        match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok().map(|n| (TYPE_INT_HEX, n)),
            None => v.parse::<i32>().ok().map(|n| (TYPE_INT_DEC, n as u32)),
        }
    };
    let boolean = |v: &str| match v {
        "true" => Some(0xffff_ffff),
        "false" => Some(0),
        _ => None,
    };
    let string = || Typed { raw: Some(v.into()), ty: TYPE_STRING, data: 0 };
    let num = |(ty, data)| Typed { raw: None, ty, data };
    let bad = |what: &str| format!("android:{name}={v:?}: expected {what}");
    if v.starts_with('@') && !matches!(kind, Ref | RefOrStr) {
        return Err(bad("a literal value (no resources in this build)"));
    }
    Ok(match kind {
        Str => string(),
        Bool => num((TYPE_INT_BOOLEAN, boolean(v).ok_or_else(|| bad("true or false"))?)),
        Int => num(int(v).ok_or_else(|| bad("an integer"))?),
        StrOrInt => int(v).map(num).unwrap_or_else(string),
        Value => match (boolean(v), int(v)) {
            (Some(b), _) => num((TYPE_INT_BOOLEAN, b)),
            (_, Some(n)) => num(n),
            _ => string(),
        },
        Ref | RefOrStr => match v.strip_prefix("@android:") {
            Some(r) => match FRAMEWORK_REFS.iter().find(|(n, _)| *n == r) {
                Some(&(_, id)) => Typed { raw: None, ty: TYPE_REFERENCE, data: id },
                None => return Err(bad("a known framework resource (see FRAMEWORK_REFS in axml.rs)")),
            },
            None if matches!(kind, RefOrStr) && !v.starts_with('@') => string(),
            None => return Err(bad("@android:<type>/<name> (no app resources in this build)")),
        },
        Enum(values) => match values.iter().find(|(n, _)| *n == v) {
            Some(&(_, n)) => num((TYPE_INT_DEC, n as u32)),
            None => num(int(v).ok_or_else(|| bad("one of the enum names"))?),
        },
        Flags(values) => {
            let mut data = 0;
            for flag in v.split('|').map(str::trim) {
                data |= match values.iter().find(|(n, _)| *n == flag) {
                    Some(&(_, bits)) => bits,
                    None => return Err(bad("flag names joined with |")),
                };
            }
            num((TYPE_INT_HEX, data))
        }
    })
}

/// The string pool: attribute names with resource ids first (their index is their slot in the
/// resource map), then every other string. Kept apart so a plain string never picks up an id.
#[derive(Default)]
struct Pool {
    strings: Vec<String>,
    ids: Vec<u32>,
    attr_names: HashMap<u32, u32>,
    plain: HashMap<String, u32>,
}

impl Pool {
    fn attr_name(&mut self, name: &str, id: u32) {
        if !self.attr_names.contains_key(&id) {
            self.attr_names.insert(id, self.strings.len() as u32);
            self.strings.push(name.into());
            self.ids.push(id);
        }
    }

    fn get(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.plain.get(s) {
            return i;
        }
        let i = self.strings.len() as u32;
        self.strings.push(s.into());
        self.plain.insert(s.into(), i);
        i
    }
}

struct Attr {
    ns: u32,
    name: u32,
    id: Option<u32>,
    sort_name: String,
    value: Typed,
}

struct Writer {
    pool: Pool,
    body: Vec<u8>,
    android_ns: u32,
}

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend(v.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend(v.to_le_bytes());
}

/// A chunk header: type, header size, total size.
fn chunk(out: &mut Vec<u8>, ty: u16, header: u16, size: usize) {
    put16(out, ty);
    put16(out, header);
    put32(out, size as u32);
}

impl Writer {
    fn element(&mut self, e: &Element) -> Result<(), String> {
        let ctx = |m: String| format!("AndroidManifest.xml:{}: <{}> {m}", e.line, e.name);
        let mut attrs = Vec::new();
        for (name, value) in &e.attrs {
            if name.starts_with("xmlns") || name.starts_with("tools:") {
                continue;
            }
            let attr = match name.split_once(':') {
                Some(("android", local)) => {
                    let Some(&(_, id, kind)) = ATTRS.iter().find(|(n, ..)| *n == local) else {
                        return Err(ctx(format!("android:{local} is not in axml.rs's attribute table")));
                    };
                    let value = typed_value(kind, local, value).map_err(ctx)?;
                    Attr { ns: self.android_ns, name: 0, id: Some(id), sort_name: local.into(), value }
                }
                Some((prefix, _)) => return Err(ctx(format!("unknown namespace prefix {prefix}"))),
                None => {
                    let value = Typed { raw: Some(value.clone()), ty: TYPE_STRING, data: 0 };
                    Attr { ns: NONE, name: self.pool.get(name), id: None, sort_name: name.clone(), value }
                }
            };
            attrs.push(attr);
        }
        // Attributes with ids first, by id (the framework binary-searches them), then by name.
        attrs.sort_by(|a, b| match (a.id, b.id) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.sort_name.cmp(&b.sort_name),
        });
        for a in &mut attrs {
            if let Some(id) = a.id {
                a.name = self.pool.attr_names[&id];
            }
        }

        let name = self.pool.get(&e.name);
        let b = &mut self.body;
        chunk(b, RES_XML_START_ELEMENT_TYPE, 16, 36 + 20 * attrs.len());
        put32(b, e.line);
        put32(b, NONE); // comment
        put32(b, NONE); // ns
        put32(b, name);
        put16(b, 20); // attributeStart
        put16(b, 20); // attributeSize
        put16(b, attrs.len() as u16);
        put16(b, 0); // idIndex
        put16(b, 0); // classIndex
        put16(b, 0); // styleIndex
        for a in &attrs {
            let raw = a.value.raw.as_ref().map(|r| self.pool.get(r));
            let data = if a.value.ty == TYPE_STRING { raw.unwrap() } else { a.value.data };
            let b = &mut self.body;
            put32(b, a.ns);
            put32(b, a.name);
            put32(b, raw.unwrap_or(NONE));
            put16(b, 8); // Res_value size
            b.push(0);
            b.push(a.value.ty);
            put32(b, data);
        }
        for c in &e.children {
            self.element(c)?;
        }
        let b = &mut self.body;
        chunk(b, RES_XML_END_ELEMENT_TYPE, 16, 24);
        put32(b, e.line);
        put32(b, NONE);
        put32(b, NONE);
        put32(b, name);
        Ok(())
    }

    fn namespace(&mut self, ty: u16, prefix: u32, line: u32) {
        let b = &mut self.body;
        chunk(b, ty, 16, 24);
        put32(b, line);
        put32(b, NONE);
        put32(b, prefix);
        put32(b, self.android_ns);
    }
}

/// UTF-8 string pool entry lengths: 1 byte, or 2 with the high bit set.
fn pool_len(out: &mut Vec<u8>, n: usize) {
    if n > 0x7f {
        out.push(0x80 | (n >> 8) as u8);
    }
    out.push(n as u8);
}

fn string_pool(strings: &[String]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for s in strings {
        offsets.push(data.len() as u32);
        pool_len(&mut data, s.encode_utf16().count());
        pool_len(&mut data, s.len());
        data.extend(s.as_bytes());
        data.push(0);
    }
    while data.len() % 4 != 0 {
        data.push(0);
    }
    let header = 28;
    let strings_start = header + 4 * strings.len();
    let mut out = Vec::new();
    chunk(&mut out, RES_STRING_POOL_TYPE, header as u16, strings_start + data.len());
    put32(&mut out, strings.len() as u32);
    put32(&mut out, 0); // styleCount
    put32(&mut out, UTF8_FLAG);
    put32(&mut out, strings_start as u32);
    put32(&mut out, 0); // stylesStart
    offsets.iter().for_each(|&o| put32(&mut out, o));
    out.extend(data);
    out
}

/// Compiles a parsed manifest. The root must declare the android namespace.
pub fn compile(root: &Element) -> Result<Vec<u8>, String> {
    let declared = root.attrs.iter().find(|(n, v)| n == "xmlns:android" && v == ANDROID_NS);
    if declared.is_none() {
        let root = &root.name;
        return Err(format!("AndroidManifest.xml: <{root}> must declare xmlns:android=\"{ANDROID_NS}\""));
    }
    for (n, v) in &root.attrs {
        if let Some(prefix) = n.strip_prefix("xmlns:")
            && prefix != "android"
            && !(prefix == "tools" && v == TOOLS_NS)
        {
            return Err(format!("AndroidManifest.xml: unsupported namespace {n}={v:?}"));
        }
    }
    let mut w = Writer { pool: Pool::default(), body: Vec::new(), android_ns: 0 };
    // The resource-mapped names take the low string indices, in id order as aapt2 writes them.
    let mut mapped = std::collections::BTreeMap::new();
    let mut stack = vec![root];
    while let Some(e) = stack.pop() {
        for (name, _) in &e.attrs {
            let local = name.strip_prefix("android:");
            if let Some(&(n, id, _)) = local.and_then(|l| ATTRS.iter().find(|a| a.0 == l)) {
                mapped.insert(id, n);
            }
        }
        stack.extend(&e.children);
    }
    for (id, name) in mapped {
        w.pool.attr_name(name, id);
    }
    w.android_ns = w.pool.get(ANDROID_NS);
    let prefix = w.pool.get("android");
    w.namespace(RES_XML_START_NAMESPACE_TYPE, prefix, root.line);
    w.element(root)?;
    w.namespace(RES_XML_END_NAMESPACE_TYPE, prefix, root.line);

    let pool = string_pool(&w.pool.strings);
    let mut map = Vec::new();
    chunk(&mut map, RES_XML_RESOURCE_MAP_TYPE, 8, 8 + 4 * w.pool.ids.len());
    w.pool.ids.iter().for_each(|&id| put32(&mut map, id));
    let mut out = Vec::new();
    chunk(&mut out, RES_XML_TYPE, 8, 8 + pool.len() + map.len() + w.body.len());
    out.extend(pool);
    out.extend(map);
    out.extend(w.body);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xml() {
        let xml = "<?xml version=\"1.0\"?>\n<!-- c -->\n<a x='1 &amp; &#x41;'>\n  <b y=\"2\"/>\n  <!-- d --><c></c>\n</a>";
        let e = parse(xml).unwrap();
        assert_eq!(e.name, "a");
        assert_eq!(e.attrs, [("x".to_string(), "1 & A".to_string())]);
        assert_eq!(e.children.len(), 2);
        assert_eq!((e.children[0].name.as_str(), e.children[0].line), ("b", 4));
        assert!(parse("<a><b></a>").is_err());
        assert!(parse("<a>text</a>").is_err());
        assert!(parse("<a x='1' x='2'/>").is_err());
    }

    #[test]
    fn typed_values() {
        let t = |name: &str, v: &str| {
            let kind = ATTRS.iter().find(|a| a.0 == name).unwrap().2;
            typed_value(kind, name, v).map(|t| (t.ty, t.data, t.raw))
        };
        assert_eq!(t("exported", "true"), Ok((TYPE_INT_BOOLEAN, 0xffff_ffff, None)));
        assert_eq!(t("versionCode", "1000"), Ok((TYPE_INT_DEC, 1000, None)));
        assert_eq!(t("minSdkVersion", "31"), Ok((TYPE_INT_DEC, 31, None)));
        assert_eq!(t("launchMode", "singleTask"), Ok((TYPE_INT_DEC, 2, None)));
        assert_eq!(t("screenOrientation", "unspecified"), Ok((TYPE_INT_DEC, 0xffff_ffff, None)));
        assert_eq!(t("configChanges", "orientation|screenSize"), Ok((TYPE_INT_HEX, 0x480, None)));
        assert_eq!(t("foregroundServiceType", "connectedDevice"), Ok((TYPE_INT_HEX, 0x10, None)));
        assert_eq!(t("theme", "@android:style/Theme.NoTitleBar"), Ok((TYPE_REFERENCE, 0x01030006, None)));
        assert_eq!(t("label", "cds"), Ok((TYPE_STRING, 0, Some("cds".into()))));
        assert_eq!(t("value", "cds_android"), Ok((TYPE_STRING, 0, Some("cds_android".into()))));
        assert!(t("exported", "yes").is_err());
        assert!(t("label", "@string/app_name").is_err());
        assert!(t("configChanges", "orientation|nope").is_err());
    }

    #[test]
    fn compiles_chunks() {
        let xml = format!(
            "<manifest xmlns:android=\"{ANDROID_NS}\" package=\"p\"><application android:label=\"l\" \
             android:hasCode=\"false\"/></manifest>"
        );
        let out = compile(&parse(&xml).unwrap()).unwrap();
        assert_eq!(&out[..4], [3, 0, 8, 0]);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize, out.len());
        // The resource map lists label (0x01010001), then hasCode (0x0101000c).
        let pool_size = u32::from_le_bytes(out[12..16].try_into().unwrap()) as usize;
        let map = &out[8 + pool_size..];
        assert_eq!(&map[..2], [0x80, 0x01]);
        assert_eq!(u32::from_le_bytes(map[8..12].try_into().unwrap()), 0x01010001);
        assert_eq!(u32::from_le_bytes(map[12..16].try_into().unwrap()), 0x0101000c);
        assert!(compile(&parse("<manifest/>").unwrap()).is_err());
        let unknown = xml.replace("android:hasCode", "android:bogus");
        assert!(compile(&parse(&unknown).unwrap()).unwrap_err().contains("android:bogus"));
    }
}
