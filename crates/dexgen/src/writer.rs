//! The dex writer. Layout (all offsets absolute):
//!
//! ```text
//! header | string_ids | type_ids | proto_ids | field_ids | method_ids | class_defs
//! | data: code_items, type_lists, string_data, class_data, map_list
//! ```
//!
//! References are collected first as strings, then every id table is sorted the way the format
//! requires (strings by UTF-16 code units; types by string index; protos by return then
//! parameter types; fields and methods by class, name, then type or proto), and only then is
//! the code emitted, since instructions embed those indices.

use std::collections::{BTreeSet, HashMap};

use sha1::{Digest, Sha1};

use crate::{Class, Constructor};

const ACC_PUBLIC: u32 = 0x1;
const ACC_STATIC: u32 = 0x8;
const ACC_NATIVE: u32 = 0x100;
const ACC_CONSTRUCTOR: u32 = 0x1_0000;
const NO_INDEX: u32 = 0xffff_ffff;
const HEADER_SIZE: u32 = 0x70;

// map_list item types.
const TYPE_HEADER_ITEM: u16 = 0x0000;
const TYPE_STRING_ID_ITEM: u16 = 0x0001;
const TYPE_TYPE_ID_ITEM: u16 = 0x0002;
const TYPE_PROTO_ID_ITEM: u16 = 0x0003;
const TYPE_FIELD_ID_ITEM: u16 = 0x0004;
const TYPE_METHOD_ID_ITEM: u16 = 0x0005;
const TYPE_CLASS_DEF_ITEM: u16 = 0x0006;
const TYPE_MAP_LIST: u16 = 0x1000;
const TYPE_TYPE_LIST: u16 = 0x1001;
const TYPE_CLASS_DATA_ITEM: u16 = 0x2000;
const TYPE_CODE_ITEM: u16 = 0x2001;
const TYPE_STRING_DATA_ITEM: u16 = 0x2002;

// Opcodes.
const OP_RETURN_VOID: u16 = 0x0e;
const OP_MOVE_FROM16: u16 = 0x02;
const OP_MOVE_WIDE_FROM16: u16 = 0x05;
const OP_MOVE_OBJECT_FROM16: u16 = 0x08;
const OP_CONST_STRING: u16 = 0x1a;
const OP_CONST_STRING_JUMBO: u16 = 0x1b;
const OP_IPUT: u16 = 0x59; // + 0..6: iput, -wide, -object, -boolean, -byte, -char, -short
const OP_INVOKE_DIRECT: u16 = 0x70;
const OP_INVOKE_STATIC: u16 = 0x71;
const OP_INVOKE_DIRECT_RANGE: u16 = 0x76;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Proto {
    ret: String,
    params: Vec<String>,
}

impl Proto {
    fn parse(descriptor: &str) -> Proto {
        let bad = || panic!("dexgen: bad method descriptor {descriptor:?}");
        let Some(rest) = descriptor.strip_prefix('(') else { bad() };
        let Some((params, ret)) = rest.split_once(')') else { bad() };
        let params = parse_types(params).unwrap_or_else(|| bad());
        let ret_ok = ret == "V" || parse_types(ret).is_some_and(|t| t.len() == 1);
        if !ret_ok || params.iter().any(|p| p == "V") {
            bad();
        }
        Proto { ret: ret.to_string(), params }
    }

    fn shorty(&self) -> String {
        std::iter::once(&self.ret).chain(&self.params).map(|t| shorty_char(t)).collect()
    }

    /// Registers the parameters take (longs and doubles take two).
    fn words(&self) -> u16 {
        self.params.iter().map(|t| width(t)).sum()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MethodRef {
    class: String,
    name: String,
    proto: Proto,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FieldRef {
    class: String,
    name: String,
    ty: String,
}

enum Body {
    Native,
    /// `invoke-direct super.<init>` with the leading parameters, then `iput` the rest.
    Init { super_init: MethodRef, stores: Vec<FieldRef> },
    /// `System.loadLibrary(library)`.
    Clinit { library: String },
}

struct Method {
    id: MethodRef,
    access: u32,
    body: Body,
}

struct ClassPlan {
    ty: String,
    superclass: String,
    interfaces: Vec<String>,
    fields: Vec<FieldRef>,
    methods: Vec<Method>,
}

fn load_library_ref() -> MethodRef {
    MethodRef {
        class: "Ljava/lang/System;".into(),
        name: "loadLibrary".into(),
        proto: Proto { ret: "V".into(), params: vec!["Ljava/lang/String;".into()] },
    }
}

/// Splits concatenated type descriptors (`IJLjava/lang/String;[B`), or None if malformed.
fn parse_types(s: &str) -> Option<Vec<String>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        while b[i] == b'[' {
            i += 1;
            if i == b.len() {
                return None;
            }
        }
        match b[i] {
            b'Z' | b'B' | b'S' | b'C' | b'I' | b'J' | b'F' | b'D' => i += 1,
            b'V' if i == start => i += 1, // only valid alone; callers reject it as a parameter
            b'L' => {
                let end = i + s[i..].find(';')?;
                let name = &s[i + 1..end];
                if name.is_empty() || name.contains(['.', '[', '(', ')']) {
                    return None;
                }
                i = end + 1;
            }
            _ => return None,
        }
        out.push(s[start..i].to_string());
    }
    Some(out)
}

fn class_descriptor(binary_name: &str) -> String {
    let d = format!("L{binary_name};");
    match parse_types(&d) {
        Some(t) if t.len() == 1 => d,
        _ => panic!("dexgen: bad class name {binary_name:?} (use the org/example/Name form)"),
    }
}

fn field_type(ty: &str) -> String {
    match parse_types(ty) {
        Some(t) if t.len() == 1 && ty != "V" => ty.to_string(),
        _ => panic!("dexgen: bad field type {ty:?}"),
    }
}

fn shorty_char(ty: &str) -> char {
    match ty.as_bytes()[0] {
        b'[' | b'L' => 'L',
        c => c as char,
    }
}

fn width(ty: &str) -> u16 {
    if ty == "J" || ty == "D" { 2 } else { 1 }
}

fn plan(c: &Class) -> ClassPlan {
    let ty = class_descriptor(c.name);
    let superclass = class_descriptor(c.superclass);
    let interfaces = c.interfaces.iter().map(|i| class_descriptor(i)).collect();

    let mut fields: Vec<FieldRef> = Vec::new();
    for f in &c.fields {
        if fields.iter().any(|g| g.name == f.name) {
            panic!("dexgen: {}: duplicate field {}", c.name, f.name);
        }
        fields.push(FieldRef { class: ty.clone(), name: f.name.into(), ty: field_type(f.ty) });
    }

    let default_ctor = [Constructor { descriptor: "()V", super_descriptor: "()V", store: vec![] }];
    let ctors = if c.constructors.is_empty() { &default_ctor[..] } else { &c.constructors[..] };
    let mut methods = Vec::new();
    for k in ctors {
        let proto = Proto::parse(k.descriptor);
        let sup = Proto::parse(k.super_descriptor);
        let ctx = || format!("dexgen: {} constructor {}", c.name, k.descriptor);
        if proto.ret != "V" || sup.ret != "V" {
            panic!("{}: constructors return V", ctx());
        }
        let Some(rest) = proto.params.strip_prefix(&sup.params[..]) else {
            panic!("{}: must start with the super parameters {}", ctx(), k.super_descriptor);
        };
        if rest.len() != k.store.len() {
            let (n, m) = (rest.len(), k.store.len());
            panic!("{}: {n} parameters left after super, {m} fields to store", ctx());
        }
        let stores = rest
            .iter()
            .zip(&k.store)
            .map(|(pty, name)| match fields.iter().find(|f| f.name == *name) {
                Some(f) if f.ty == *pty => f.clone(),
                Some(f) => panic!("{}: field {name} is {}, parameter is {pty}", ctx(), f.ty),
                None => panic!("{}: no field {name}", ctx()),
            })
            .collect();
        let super_init = MethodRef { class: superclass.clone(), name: "<init>".into(), proto: sup };
        methods.push(Method {
            id: MethodRef { class: ty.clone(), name: "<init>".into(), proto },
            access: ACC_PUBLIC | ACC_CONSTRUCTOR,
            body: Body::Init { super_init, stores },
        });
    }
    if let Some(library) = c.load_library {
        methods.push(Method {
            id: MethodRef { class: ty.clone(), name: "<clinit>".into(), proto: Proto::parse("()V") },
            access: ACC_STATIC | ACC_CONSTRUCTOR,
            body: Body::Clinit { library: library.into() },
        });
    }
    for m in &c.methods {
        if m.name.is_empty() || m.name.contains(['<', '>', '(', ')', ';', '/', '.', '[']) {
            panic!("dexgen: {}: bad method name {:?}", c.name, m.name);
        }
        let static_flag = if m.is_static { ACC_STATIC } else { 0 };
        methods.push(Method {
            id: MethodRef { class: ty.clone(), name: m.name.into(), proto: Proto::parse(m.descriptor) },
            access: ACC_PUBLIC | ACC_NATIVE | static_flag,
            body: Body::Native,
        });
    }
    for (i, m) in methods.iter().enumerate() {
        if methods[..i].iter().any(|n| n.id == m.id) {
            panic!("dexgen: {}: duplicate method {}{:?}", c.name, m.id.name, m.id.proto);
        }
    }
    ClassPlan { ty, superclass, interfaces, fields, methods }
}

/// Orders classes so a superclass or interface defined in the same file comes first, as the
/// format requires; otherwise keeps the given order.
fn order(plans: Vec<ClassPlan>) -> Vec<ClassPlan> {
    let mut left = plans;
    let mut out: Vec<ClassPlan> = Vec::new();
    while !left.is_empty() {
        let ready = left.iter().position(|p| {
            std::iter::once(&p.superclass)
                .chain(&p.interfaces)
                .all(|dep| !left.iter().any(|q| q.ty == *dep))
        });
        let Some(i) = ready else { panic!("dexgen: cyclic class hierarchy") };
        out.push(left.remove(i));
    }
    for (i, p) in out.iter().enumerate() {
        if out[..i].iter().any(|q| q.ty == p.ty) {
            panic!("dexgen: class {} defined twice", p.ty);
        }
    }
    out
}

/// The sorted id tables, and lookups into them.
struct Ids {
    strings: Vec<String>,
    string_idx: HashMap<String, u32>,
    types: Vec<String>,
    type_idx: HashMap<String, u32>,
    protos: Vec<Proto>,
    proto_idx: HashMap<Proto, u32>,
    fields: Vec<FieldRef>,
    field_idx: HashMap<FieldRef, u32>,
    methods: Vec<MethodRef>,
    method_idx: HashMap<MethodRef, u32>,
}

impl Ids {
    fn collect(plans: &[ClassPlan]) -> Ids {
        let mut methods: Vec<MethodRef> = Vec::new();
        let mut fields: Vec<FieldRef> = Vec::new();
        let mut strings: BTreeSet<String> = BTreeSet::new();
        let mut types: BTreeSet<String> = BTreeSet::new();
        for p in plans {
            types.insert(p.ty.clone());
            types.insert(p.superclass.clone());
            types.extend(p.interfaces.iter().cloned());
            fields.extend(p.fields.iter().cloned());
            for m in &p.methods {
                methods.push(m.id.clone());
                match &m.body {
                    Body::Native => {}
                    Body::Init { super_init, .. } => methods.push(super_init.clone()),
                    Body::Clinit { library } => {
                        strings.insert(library.clone());
                        methods.push(load_library_ref());
                    }
                }
            }
        }
        let mut protos: BTreeSet<Proto> = BTreeSet::new();
        for m in &methods {
            types.insert(m.class.clone());
            strings.insert(m.name.clone());
            protos.insert(m.proto.clone());
        }
        for f in &fields {
            types.insert(f.class.clone());
            types.insert(f.ty.clone());
            strings.insert(f.name.clone());
        }
        for p in &protos {
            strings.insert(p.shorty());
            types.insert(p.ret.clone());
            types.extend(p.params.iter().cloned());
        }
        strings.extend(types.iter().cloned());

        let mut strings: Vec<String> = strings.into_iter().collect();
        strings.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let string_idx = index(&strings);
        // Types are strings, so string order is type order.
        let mut types: Vec<String> = types.into_iter().collect();
        types.sort_by_key(|t| string_idx[t]);
        let type_idx = index(&types);

        let mut protos: Vec<Proto> = protos.into_iter().collect();
        protos.sort_by_key(|p| (type_idx[&p.ret], p.params.iter().map(|t| type_idx[t]).collect::<Vec<_>>()));
        let proto_idx = index(&protos);

        let mut fields = dedup(fields);
        fields.sort_by_key(|f| (type_idx[&f.class], string_idx[&f.name], type_idx[&f.ty]));
        let field_idx = index(&fields);

        let mut methods = dedup(methods);
        methods.sort_by_key(|m| (type_idx[&m.class], string_idx[&m.name], proto_idx[&m.proto]));
        let method_idx = index(&methods);
        if methods.len() > 0x1_0000 || fields.len() > 0x1_0000 || types.len() > 0x1_0000 {
            panic!("dexgen: more than 65536 methods, fields or types");
        }

        #[rustfmt::skip]
        let ids = Ids {
            strings, string_idx, types, type_idx, protos, proto_idx, fields, field_idx, methods, method_idx,
        };
        ids
    }
}

fn index<T: Clone + Eq + std::hash::Hash>(items: &[T]) -> HashMap<T, u32> {
    items.iter().enumerate().map(|(i, t)| (t.clone(), i as u32)).collect()
}

fn dedup<T: Eq + std::hash::Hash + Clone>(items: Vec<T>) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    items.into_iter().filter(|t| seen.insert(t.clone())).collect()
}

struct Code {
    registers: u16,
    ins: u16,
    outs: u16,
    insns: Vec<u16>,
}

/// `invoke-kind {first .. first+count-1}`: the 35c form when it fits, else the /range form.
fn invoke(insns: &mut Vec<u16>, op: u16, op_range: u16, method: u32, first: u16, count: u16) {
    let method = method as u16; // < 65536, checked in Ids::collect
    if count <= 5 && first + count <= 16 {
        let regs: Vec<u16> = (first..first + count).collect();
        let r = |i: usize| regs.get(i).copied().unwrap_or(0);
        insns.push(count << 12 | r(4) << 8 | op);
        insns.push(method);
        insns.push(r(3) << 12 | r(2) << 8 | r(1) << 4 | r(0));
    } else {
        insns.extend([count << 8 | op_range, method, first]);
    }
}

fn iput_op(ty: &str) -> u16 {
    OP_IPUT
        + match shorty_char(ty) {
            'I' | 'F' => 0,
            'J' | 'D' => 1,
            'L' => 2,
            'Z' => 3,
            'B' => 4,
            'C' => 5,
            'S' => 6,
            c => unreachable!("field type {c}"),
        }
}

fn code_init(ids: &Ids, m: &Method, super_init: &MethodRef, stores: &[FieldRef]) -> Code {
    let ins = 1 + m.id.proto.words();
    let super_words = 1 + super_init.proto.words();
    // iput takes 4-bit registers; when a value sits above v15, copy it to v1(-v2), `this` to v0.
    let highest = if stores.is_empty() { 0 } else { ins - 1 };
    let locals = if highest > 15 { 3 } else { 0 };
    let this = locals;
    let mut insns = Vec::new();
    let init = ids.method_idx[super_init];
    invoke(&mut insns, OP_INVOKE_DIRECT, OP_INVOKE_DIRECT_RANGE, init, this, super_words);
    let mut reg = this + super_words;
    if locals > 0 {
        insns.extend([OP_MOVE_OBJECT_FROM16, this]);
    }
    for f in stores {
        let field = ids.field_idx[f] as u16;
        let (obj, val) = if locals == 0 {
            (this, reg)
        } else {
            let mov = match width(&f.ty) {
                2 => OP_MOVE_WIDE_FROM16,
                _ if shorty_char(&f.ty) == 'L' => OP_MOVE_OBJECT_FROM16,
                _ => OP_MOVE_FROM16,
            };
            insns.extend([1 << 8 | mov, reg]);
            (0, 1)
        };
        insns.extend([obj << 12 | val << 8 | iput_op(&f.ty), field]);
        reg += width(&f.ty);
    }
    insns.push(OP_RETURN_VOID);
    Code { registers: locals + ins, ins, outs: super_words, insns }
}

fn code_clinit(ids: &Ids, library: &str) -> Code {
    let s = ids.string_idx[library];
    let mut insns = if s <= 0xffff {
        vec![OP_CONST_STRING, s as u16]
    } else {
        vec![OP_CONST_STRING_JUMBO, s as u16, (s >> 16) as u16]
    };
    invoke(&mut insns, OP_INVOKE_STATIC, 0, ids.method_idx[&load_library_ref()], 0, 1);
    insns.push(OP_RETURN_VOID);
    Code { registers: 1, ins: 0, outs: 1, insns }
}

fn uleb128(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Modified UTF-8: UTF-16 code units encoded one by one, NUL as two bytes.
fn mutf8(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for u in s.encode_utf16() {
        match u {
            0x01..=0x7f => out.push(u as u8),
            0x00 | 0x80..=0x7ff => out.extend([0xc0 | (u >> 6) as u8, 0x80 | (u & 0x3f) as u8]),
            _ => out.extend([
                0xe0 | (u >> 12) as u8,
                0x80 | ((u >> 6) & 0x3f) as u8,
                0x80 | (u & 0x3f) as u8,
            ]),
        }
    }
    out
}

pub(crate) fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend(v.to_le_bytes());
}

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend(v.to_le_bytes());
}

fn align4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// The data section, built at its final file offset.
struct Data {
    base: u32,
    bytes: Vec<u8>,
    /// (type, count, offset) per map_list entry.
    map: Vec<(u16, u32, u32)>,
}

impl Data {
    fn offset(&self) -> u32 {
        self.base + self.bytes.len() as u32
    }

    fn section(&mut self, ty: u16, count: usize, start: u32) {
        if count > 0 {
            self.map.push((ty, count as u32, start));
        }
    }
}

pub(crate) fn write(classes: &[Class]) -> Vec<u8> {
    let plans = order(classes.iter().map(plan).collect());
    let ids = Ids::collect(&plans);

    let (ns, nt, np) = (ids.strings.len(), ids.types.len(), ids.protos.len());
    let (nf, nm, nc) = (ids.fields.len(), ids.methods.len(), plans.len());
    let string_ids_off = HEADER_SIZE;
    let type_ids_off = string_ids_off + 4 * ns as u32;
    let proto_ids_off = type_ids_off + 4 * nt as u32;
    let field_ids_off = proto_ids_off + 12 * np as u32;
    let method_ids_off = field_ids_off + 8 * nf as u32;
    let class_defs_off = method_ids_off + 8 * nm as u32;
    let data_off = class_defs_off + 32 * nc as u32;
    let mut d = Data { base: data_off, bytes: Vec::new(), map: Vec::new() };

    // code_items, keyed by method.
    let start = d.offset();
    let mut code_off: HashMap<&MethodRef, u32> = HashMap::new();
    for m in plans.iter().flat_map(|p| &p.methods) {
        let code = match &m.body {
            Body::Native => continue,
            Body::Init { super_init, stores } => code_init(&ids, m, super_init, stores),
            Body::Clinit { library } => code_clinit(&ids, library),
        };
        align4(&mut d.bytes);
        code_off.insert(&m.id, d.offset());
        for v in [code.registers, code.ins, code.outs, 0] {
            put16(&mut d.bytes, v); // ..., tries_size
        }
        put32(&mut d.bytes, 0); // debug_info_off
        put32(&mut d.bytes, code.insns.len() as u32);
        code.insns.iter().for_each(|&u| put16(&mut d.bytes, u));
    }
    d.section(TYPE_CODE_ITEM, code_off.len(), start);

    // type_lists: proto parameters and class interfaces, deduplicated.
    align4(&mut d.bytes);
    let start = d.offset();
    let mut lists: HashMap<Vec<String>, u32> = HashMap::new();
    let wanted = ids.protos.iter().map(|p| &p.params).chain(plans.iter().map(|p| &p.interfaces));
    for list in wanted {
        if list.is_empty() || lists.contains_key(list) {
            continue;
        }
        align4(&mut d.bytes);
        lists.insert(list.clone(), d.offset());
        put32(&mut d.bytes, list.len() as u32);
        list.iter().for_each(|t| put16(&mut d.bytes, ids.type_idx[t] as u16));
    }
    d.section(TYPE_TYPE_LIST, lists.len(), start);
    let list_off = |l: &Vec<String>| if l.is_empty() { 0 } else { lists[l] };

    // string_data.
    let start = d.offset();
    let mut string_data_off = Vec::with_capacity(ns);
    for s in &ids.strings {
        string_data_off.push(d.offset());
        uleb128(&mut d.bytes, s.encode_utf16().count() as u32);
        d.bytes.extend(mutf8(s));
        d.bytes.push(0);
    }
    d.section(TYPE_STRING_DATA_ITEM, ns, start);

    // class_data: fields and methods by ascending index, as deltas.
    let start = d.offset();
    let mut class_data_off = Vec::with_capacity(nc);
    for p in &plans {
        class_data_off.push(d.offset());
        let mut fields: Vec<u32> = p.fields.iter().map(|f| ids.field_idx[f]).collect();
        fields.sort();
        let mut direct = Vec::new();
        let mut virt = Vec::new();
        for m in &p.methods {
            let entry = (ids.method_idx[&m.id], m.access, code_off.get(&m.id).copied().unwrap_or(0));
            let is_direct = m.access & (ACC_STATIC | ACC_CONSTRUCTOR) != 0;
            if is_direct { direct.push(entry) } else { virt.push(entry) }
        }
        direct.sort();
        virt.sort();
        for n in [0, fields.len(), direct.len(), virt.len()] {
            uleb128(&mut d.bytes, n as u32); // static_fields_size, instance_fields_size, ...
        }
        let mut prev = 0;
        for f in fields {
            uleb128(&mut d.bytes, f - prev);
            uleb128(&mut d.bytes, ACC_PUBLIC);
            prev = f;
        }
        for list in [direct, virt] {
            let mut prev = 0;
            for (idx, access, code) in list {
                uleb128(&mut d.bytes, idx - prev);
                uleb128(&mut d.bytes, access);
                uleb128(&mut d.bytes, code);
                prev = idx;
            }
        }
    }
    d.section(TYPE_CLASS_DATA_ITEM, nc, start);

    // map_list, covering the whole file.
    align4(&mut d.bytes);
    let map_off = d.offset();
    let mut map = vec![
        (TYPE_HEADER_ITEM, 1, 0),
        (TYPE_STRING_ID_ITEM, ns as u32, string_ids_off),
        (TYPE_TYPE_ID_ITEM, nt as u32, type_ids_off),
        (TYPE_PROTO_ID_ITEM, np as u32, proto_ids_off),
        (TYPE_FIELD_ID_ITEM, nf as u32, field_ids_off),
        (TYPE_METHOD_ID_ITEM, nm as u32, method_ids_off),
        (TYPE_CLASS_DEF_ITEM, nc as u32, class_defs_off),
    ];
    map.retain(|&(_, n, _)| n > 0);
    map.append(&mut d.map);
    map.push((TYPE_MAP_LIST, 1, map_off));
    put32(&mut d.bytes, map.len() as u32);
    for (ty, n, off) in map {
        put16(&mut d.bytes, ty);
        put16(&mut d.bytes, 0);
        put32(&mut d.bytes, n);
        put32(&mut d.bytes, off);
    }

    // Header and id tables.
    let file_size = data_off + d.bytes.len() as u32;
    let or0 = |n: usize, off: u32| if n == 0 { 0 } else { off };
    let mut out = Vec::with_capacity(file_size as usize);
    out.extend(b"dex\n035\0");
    out.extend([0; 24]); // checksum, signature: filled in last
    for v in [file_size, HEADER_SIZE, 0x1234_5678, 0, 0, map_off] {
        put32(&mut out, v); // ..., endian_tag, link_size, link_off, map_off
    }
    for (n, off) in [
        (ns, string_ids_off),
        (nt, type_ids_off),
        (np, proto_ids_off),
        (nf, field_ids_off),
        (nm, method_ids_off),
        (nc, class_defs_off),
    ] {
        put32(&mut out, n as u32);
        put32(&mut out, or0(n, off));
    }
    put32(&mut out, d.bytes.len() as u32);
    put32(&mut out, data_off);
    assert_eq!(out.len() as u32, HEADER_SIZE);

    string_data_off.iter().for_each(|&o| put32(&mut out, o));
    ids.types.iter().for_each(|t| put32(&mut out, ids.string_idx[t]));
    for p in &ids.protos {
        put32(&mut out, ids.string_idx[&p.shorty()]);
        put32(&mut out, ids.type_idx[&p.ret]);
        put32(&mut out, list_off(&p.params));
    }
    for f in &ids.fields {
        put16(&mut out, ids.type_idx[&f.class] as u16);
        put16(&mut out, ids.type_idx[&f.ty] as u16);
        put32(&mut out, ids.string_idx[&f.name]);
    }
    for m in &ids.methods {
        put16(&mut out, ids.type_idx[&m.class] as u16);
        put16(&mut out, ids.proto_idx[&m.proto] as u16);
        put32(&mut out, ids.string_idx[&m.name]);
    }
    for (p, &data) in plans.iter().zip(&class_data_off) {
        put32(&mut out, ids.type_idx[&p.ty]);
        put32(&mut out, ACC_PUBLIC);
        put32(&mut out, ids.type_idx[&p.superclass]);
        put32(&mut out, list_off(&p.interfaces));
        put32(&mut out, NO_INDEX); // source_file_idx
        put32(&mut out, 0); // annotations_off
        put32(&mut out, data);
        put32(&mut out, 0); // static_values_off
    }
    assert_eq!(out.len() as u32, data_off);
    out.extend(d.bytes);

    let signature = Sha1::digest(&out[32..]);
    out[12..32].copy_from_slice(&signature);
    let checksum = adler32(&out[12..]);
    out[8..12].copy_from_slice(&checksum.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Field, NativeMethod};

    fn u32_at(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
    }

    #[test]
    fn leb_mutf8_adler() {
        let mut v = Vec::new();
        for n in [0, 1, 127, 128, 300, 0xffff_ffff] {
            uleb128(&mut v, n);
        }
        assert_eq!(v, [0, 1, 0x7f, 0x80, 1, 0xac, 2, 0xff, 0xff, 0xff, 0xff, 0x0f]);
        assert_eq!(mutf8("a\0é€😀"), b"a\xc0\x80\xc3\xa9\xe2\x82\xac\xed\xa0\xbd\xed\xb8\x80");
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn descriptors() {
        let p = Proto::parse("(IJ[Ljava/lang/String;[[DZ)Landroid/os/IBinder;");
        assert_eq!(p.params, ["I", "J", "[Ljava/lang/String;", "[[D", "Z"]);
        assert_eq!(p.shorty(), "LIJLLZ");
        assert_eq!(p.words(), 6);
        for bad in ["()", "(V)V", "I", "(Lfoo)V", "(Q)V", "()VV", "([)V", "(L;)V", "(La.b;)V"] {
            assert!(std::panic::catch_unwind(|| Proto::parse(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn invoke_forms() {
        let mut v = Vec::new();
        invoke(&mut v, OP_INVOKE_DIRECT, OP_INVOKE_DIRECT_RANGE, 7, 0, 3);
        assert_eq!(v, [0x3070, 7, 0x0210]);
        v.clear();
        invoke(&mut v, OP_INVOKE_DIRECT, OP_INVOKE_DIRECT_RANGE, 7, 2, 5);
        assert_eq!(v, [0x5670, 7, 0x5432]);
        v.clear();
        invoke(&mut v, OP_INVOKE_DIRECT, OP_INVOKE_DIRECT_RANGE, 7, 0, 6);
        assert_eq!(v, [0x0676, 7, 0]);
    }

    fn ctor(descriptor: &'static str, super_descriptor: &'static str, store: Vec<&'static str>) -> Constructor {
        Constructor { descriptor, super_descriptor, store }
    }

    fn sample() -> Vec<Class> {
        vec![
            Class {
                name: "a/B",
                superclass: "a/A",
                interfaces: vec![],
                load_library: None,
                fields: vec![Field { name: "x", ty: "J" }],
                constructors: vec![ctor("(IJ)V", "(I)V", vec!["x"])],
                methods: vec![],
            },
            Class {
                name: "a/A",
                superclass: "java/lang/Object",
                interfaces: vec!["java/lang/Runnable"],
                load_library: Some("x"),
                fields: vec![Field { name: "n", ty: "I" }],
                constructors: vec![ctor("(I)V", "()V", vec!["n"])],
                methods: vec![
                    NativeMethod { name: "run", descriptor: "()V", is_static: false },
                    NativeMethod { name: "f", descriptor: "(D)D", is_static: true },
                ],
            },
        ]
    }

    #[test]
    fn header_and_order() {
        let dex = write(&sample());
        assert_eq!(&dex[..8], b"dex\n035\0");
        assert_eq!(u32_at(&dex, 32) as usize, dex.len());
        assert_eq!(u32_at(&dex, 40), 0x1234_5678);
        assert_eq!(u32_at(&dex, 8), adler32(&dex[12..]));
        assert_eq!(&dex[12..32], &Sha1::digest(&dex[32..])[..]);
        let (data_size, data_off) = (u32_at(&dex, 104), u32_at(&dex, 108));
        assert_eq!((data_off + data_size) as usize, dex.len());
        assert_eq!(data_size % 4, 0);

        // a/A must be defined before its subclass a/B.
        let plans = order(sample().iter().map(plan).collect());
        assert_eq!(plans.iter().map(|p| p.ty.as_str()).collect::<Vec<_>>(), ["La/A;", "La/B;"]);
        let ids = Ids::collect(&plans);
        assert!(ids.strings.windows(2).all(|w| w[0] < w[1]));
        assert!(ids.methods.iter().any(|m| *m == load_library_ref()));
        assert!(ids.methods.iter().any(|m| m.class == "Ljava/lang/Object;" && m.name == "<init>"));
    }

    #[test]
    fn constructor_code() {
        let plans = order(sample().iter().map(plan).collect());
        let ids = Ids::collect(&plans);
        let b = &plans[1].methods[0];
        let Body::Init { super_init, stores } = &b.body else { panic!() };
        let code = code_init(&ids, b, super_init, stores);
        // this=v0, I=v1, J=v2:v3. invoke-direct {v0, v1}, iput-wide v2, v0, return-void.
        assert_eq!((code.registers, code.ins, code.outs), (4, 4, 2));
        let (m, f) = (ids.method_idx[super_init] as u16, ids.field_idx[&stores[0]] as u16);
        assert_eq!(code.insns, [0x2070, m, 0x10, 0x025a, f, 0x0e]);
    }

    #[test]
    fn many_registers() {
        // 9 longs: ins = 19, so the stored value sits above v15 and is moved down first.
        let class = Class {
            name: "a/C",
            superclass: "java/lang/Object",
            interfaces: vec![],
            load_library: None,
            fields: vec![Field { name: "y", ty: "Ljava/lang/String;" }],
            constructors: vec![Constructor {
                descriptor: "(JJJJJJJJJLjava/lang/String;)V",
                super_descriptor: "()V",
                store: vec![],
            }],
            methods: vec![],
        };
        assert!(std::panic::catch_unwind(|| write(std::slice::from_ref(&class))).is_err(), "store count mismatch");
        let class = Class {
            fields: vec![Field { name: "y", ty: "Ljava/lang/String;" }, Field { name: "z", ty: "J" }],
            constructors: vec![Constructor {
                descriptor: "(JJJJJJJJJLjava/lang/String;J)V",
                super_descriptor: "(JJJJJJJJJ)V",
                store: vec!["y", "z"],
            }],
            superclass: "a/Base",
            ..class
        };
        let plans = vec![plan(&class)];
        let ids = Ids::collect(&plans);
        let m = &plans[0].methods[0];
        let Body::Init { super_init, stores } = &m.body else { panic!() };
        let code = code_init(&ids, m, super_init, stores);
        assert_eq!((code.registers, code.ins, code.outs), (25, 22, 19));
        let sup = ids.method_idx[super_init] as u16;
        assert_eq!(&code.insns[..3], [19 << 8 | OP_INVOKE_DIRECT_RANGE, sup, 3]);
        // move-object/from16 v0, v3; move-object/from16 v1, v22; iput-object v1, v0
        assert_eq!(&code.insns[3..7], [0x0008, 3, 0x0108, 22]);
        assert_eq!(code.insns[7], 0x015b);
        // move-wide/from16 v1, v23; iput-wide v1, v0
        assert_eq!(&code.insns[9..11], [0x0105, 23]);
        assert_eq!(code.insns[11], 0x015a);
        write(&[class]);
    }

    #[test]
    #[should_panic(expected = "no field")]
    fn missing_field() {
        let mut c = sample();
        c[0].constructors[0].store = vec!["nope"];
        write(&c);
    }
}
