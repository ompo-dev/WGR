// muguet - patch.rs
// Constantin Clerc (c22dev) - 0.1

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use wasm_encoder::reencode::{utils, Error, Reencode};
use wasm_encoder::ValType::I64;
use wasmparser::{KnownCustom, Name, Parser, Payload, TypeRef};

#[derive(Clone, Copy, PartialEq)]
enum Arg {
    Local0,
    TlsBase,

    Local1Replaced,

    MissingText,

    TxdLoaded,

    PoolGrow,
    CashWrite,
    OpusFrame,

    ResourceMap,
}

const HOOKS: &[(&str, &str, &[Arg])] = &[
    (
        "muguet_script",
        "GtaThread::Update(int)",
        &[Arg::Local0, Arg::TlsBase],
    ),
    (
        "muguet_explosion",
        "CExplosionManager::AddExplosion(CExplosionManager::CExplosionArgs&, CProjectile*, bool)",
        &[Arg::Local0],
    ),
    (
        "muguet_timewarp",
        "CTimeWarper::SetTargetTimeWarp(TW_Dir)",
        &[Arg::Local1Replaced],
    ),
    (
        "muguet_text",
        "CTextFile::GetInternal(unsigned int)",
        &[Arg::MissingText],
    ),
    (
        "muguet_txd",
        "graphics_commands::HasStreamedTxdLoaded(char const*)",
        &[Arg::TxdLoaded, Arg::TxdLoaded],
    ),
    (
        "muguet_pool",
        "rage::sysMemGrowBuddyAllocator::GrowHeap()",
        &[Arg::PoolGrow],
    ),
    (
        "muguet_cash",
        "stats_commands::CommandStatSetInt(int, int, bool)",
        &[Arg::CashWrite, Arg::CashWrite],
    ),
    (
        "muguet_opus_frame",
        "opus_decode_frame",
        &[Arg::OpusFrame; 6],
    ),
    (
        "muguet_resource_map",
        "rage::datResourceInfo::GenerateMap(rage::datResourceMap&) const",
        &[Arg::ResourceMap],
    ),
];

const SCENARIO_CHECK: &str = "CScenarioManager::PerformCollisionChecksForScenarioPoint(CScenarioManager::CollisionCheckParams const&)";
const MOVIE_PRELOAD: &str = "CMovieMgr::PreloadMovie(char const*, bool)";
const DRAW_SHARED_INIT: &str = "rage::dlDrawCommandBuffer::Initialise()";
// Fingerprint of the unmodified initializer, not of the complete game.
// An unfamiliar guest must not receive layout-dependent rewrites.
const DRAW_SHARED_INIT_SHA256: &str =
    "5112bcb514c41f92f2d99bc1ecc3d2e2e4e4b0556a531059cff7ecd9b4dc90ac";
const DAMAGE_INIT_SHA256: &str = "7e7127613b441d2c50c5d623856bc84312f15308c49c77685037d73e91463134";
const DAMAGE_OLD_CAPACITY: u16 = 16;
const DAMAGE_ITEM_BYTES: i64 = 80;
const DEPENDENCY_BUNDLE_SHA256: &str =
    "11ca8d2c04c5e843d18ff4aea4899d72c86973c6b031df334e67c446b2ae83e0";
const DEPENDENCY_ORIGINAL_OBJECT_BYTES: i64 = 84528;
const DEPENDENCY_ITEM_BYTES: i64 = 160;
const DEPENDENCY_TARGETS: &[(&str, &str, &[(u64, i64)])] = &[
    ("CSystem::RenderThreadInit()", "2e8a845462d0f4eddbb6b834ac1d84f41e5ca5259a685cc38b95efc64245f63f", &[(44957, 84528)]),
    ("rage::dlDrawListMgr::EndCurrentDrawList()", "feedc955de965649349f3cef95fe9cb3a08f51458092ed8abf154748c9541f22", &[(428, 1888)]),
    ("CopyOffMatrixSet(rage::crSkeleton const&, int&, rage::eSkelMatrixMode, CBaseModelInfo*, bool, unsigned short*, unsigned char, unsigned char, unsigned short, unsigned short, float)", "2af501b8b4ddc4067315185f5c285a764bf292d44473b5ae4fc3fb99506658af", &[(721, 512), (749, 512), (779, 1888)]),
];

pub const VERSION: u32 = 11;

pub fn dependency_capacity() -> Result<Option<u16>> {
    match std::env::var("WGR_DRAW_DEPENDENCY_CAPACITY") {
        Ok(value) => {
            let n = value
                .parse::<u16>()
                .context("invalid WGR_DRAW_DEPENDENCY_CAPACITY")?;
            anyhow::ensure!(
                (512..=2048).contains(&n),
                "WGR_DRAW_DEPENDENCY_CAPACITY must be 512..=2048"
            );
            Ok(Some(n))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// Keep every old member at its original offset. Relocate the dependency
// records to a tail allocation owned by the same object. Producer, consumer,
// allocation, and both capacity checks must agree; no bounds check removed.
fn resize_dependency<'a>(
    i: wasm_encoder::Instruction<'a>,
    expected: i64,
    n: u16,
) -> Option<wasm_encoder::Instruction<'a>> {
    use wasm_encoder::Instruction as I;
    match (expected, i) {
        (84528, I::I64Const(84528)) => Some(I::I64Const(
            DEPENDENCY_ORIGINAL_OBJECT_BYTES + i64::from(n) * DEPENDENCY_ITEM_BYTES,
        )),
        (1888, I::I64Const(1888)) => Some(I::I64Const(DEPENDENCY_ORIGINAL_OBJECT_BYTES)),
        (512, I::I32Const(512)) => Some(I::I32Const(i32::from(n))),
        _ => None,
    }
}

#[test]
fn dependency_layout_expands_without_overlapping_existing_members() {
    use wasm_encoder::Instruction as I;
    assert_eq!(DEPENDENCY_ORIGINAL_OBJECT_BYTES % 16, 0);
    let n = 1024;
    let Some(I::I64Const(end)) = resize_dependency(I::I64Const(84528), 84528, n) else {
        panic!("allocation")
    };
    let Some(I::I64Const(base)) = resize_dependency(I::I64Const(1888), 1888, n) else {
        panic!("base")
    };
    assert_eq!(base, DEPENDENCY_ORIGINAL_OBJECT_BYTES);
    assert_eq!(end - base, i64::from(n) * 160);
    assert!(matches!(
        resize_dependency(I::I32Const(512), 512, n),
        Some(I::I32Const(1024))
    ));
    assert!(resize_dependency(I::Unreachable, 512, n).is_none());
}

pub fn damage_pool_capacity() -> Result<Option<u16>> {
    match std::env::var("WGR_DAMAGE_POOL_CAPACITY") {
        Ok(value) => {
            let n = value
                .parse::<u16>()
                .context("invalid WGR_DAMAGE_POOL_CAPACITY")?;
            anyhow::ensure!(
                (DAMAGE_OLD_CAPACITY..=256).contains(&n),
                "WGR_DAMAGE_POOL_CAPACITY must be 16..=256"
            );
            Ok(Some(n))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// The original constructor initializes 16 records and terminates the free
// list. Retain that initialization, zero the extra allocated records, and
// link them before publishing the head. The original array destructor frees
// the same base allocation, and the per-vehicle queue is not enlarged.
fn extend_damage_pool(f: &mut wasm_encoder::Function, n: u16) {
    use wasm_encoder::{Instruction as I, MemArg};
    if n == DAMAGE_OLD_CAPACITY {
        return;
    }
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I64Const(
        i64::from(DAMAGE_OLD_CAPACITY) * DAMAGE_ITEM_BYTES,
    ));
    f.instruction(&I::I64Add);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I64Const(
        i64::from(n - DAMAGE_OLD_CAPACITY) * DAMAGE_ITEM_BYTES,
    ));
    f.instruction(&I::MemoryFill(0));
    for i in DAMAGE_OLD_CAPACITY - 1..n - 1 {
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::I64Const(i64::from(i + 1) * DAMAGE_ITEM_BYTES));
        f.instruction(&I::I64Add);
        f.instruction(&I::I64Store(MemArg {
            offset: i as u64 * DAMAGE_ITEM_BYTES as u64 + 64,
            align: 3,
            memory_index: 0,
        }));
    }
}

#[test]
fn damage_extension_preserves_original_records_and_allocation_guards() -> Result<()> {
    use wasm_encoder::{
        CodeSection, ExportKind, ExportSection, Function, FunctionSection, Instruction as I,
        MemorySection, MemoryType, Module, TypeSection, ValType,
    };
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I64], []);
    module.section(&types);
    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);
    let mut memory = MemorySection::new();
    memory.memory(MemoryType {
        minimum: 1,
        maximum: Some(1),
        memory64: true,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memory);
    let mut exports = ExportSection::new();
    exports.export("memory", ExportKind::Memory, 0);
    exports.export("extend", ExportKind::Func, 0);
    module.section(&exports);
    let mut f = Function::new([]);
    extend_damage_pool(&mut f, 64);
    f.instruction(&I::End);
    let mut code = CodeSection::new();
    code.function(&f);
    module.section(&code);
    let engine = wasmtime::Engine::new(&crate::engine_config())?;
    let module = wasmtime::Module::new(&engine, module.finish())?;
    let mut store = wasmtime::Store::new(&engine, ());
    let instance = wasmtime::Instance::new(&mut store, &module, &[])?;
    let memory = instance.get_memory(&mut store, "memory").unwrap();
    let base = 256usize;
    memory.data_mut(&mut store).fill(0xab);
    instance
        .get_typed_func::<i64, ()>(&mut store, "extend")?
        .call(&mut store, base as i64)?;
    let data = memory.data(&store);
    assert!(data[..base + 15 * 80 + 64].iter().all(|b| *b == 0xab));
    assert!(data[base + 15 * 80 + 72..base + 16 * 80]
        .iter()
        .all(|b| *b == 0xab));
    for i in 15..64 {
        let at = base + i * 80;
        let next = u64::from_le_bytes(data[at + 64..at + 72].try_into().unwrap());
        assert_eq!(
            next,
            if i == 63 {
                0
            } else {
                (base + (i + 1) * 80) as u64
            }
        );
        if i >= 16 {
            assert!(data[at..at + 64]
                .iter()
                .chain(&data[at + 72..at + 80])
                .all(|b| *b == 0));
        }
    }
    assert!(data[base + 64 * 80..].iter().all(|b| *b == 0xab));
    Ok(())
}

pub fn draw_shared_capacity() -> Result<Option<u16>> {
    match std::env::var("WGR_DRAW_SHARED_CAPACITY") {
        Ok(value) => parse_draw_shared_capacity(&value).map(Some),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn parse_draw_shared_capacity(value: &str) -> Result<u16> {
    let n = value
        .parse::<u16>()
        .context("invalid WGR_DRAW_SHARED_CAPACITY")?;
    anyhow::ensure!(
        (400..=1600).contains(&n) && n % 4 == 0,
        "WGR_DRAW_SHARED_CAPACITY must be 400..=1600, divisible by four"
    );
    Ok(n)
}

// The verified initializer allocates 400 * 24 bytes, initializes four
// records per iteration, and stores the capacity as u16. Change all three
// together; the runtime's bounds checks and other pools remain untouched.
fn resize_draw_shared<'a>(
    i: wasm_encoder::Instruction<'a>,
    n: u16,
    seen: &mut [u8; 3],
) -> wasm_encoder::Instruction<'a> {
    use wasm_encoder::Instruction as I;
    match i {
        I::I64Const(9600) => {
            seen[0] += 1;
            I::I64Const(i64::from(n) * 24)
        }
        I::I64Const(400) => {
            seen[1] += 1;
            I::I64Const(i64::from(n))
        }
        I::I32Const(400) => {
            seen[2] += 1;
            I::I32Const(i32::from(n))
        }
        other => other,
    }
}

#[test]
fn draw_shared_capacity_keeps_allocation_loop_and_limit_consistent() {
    use wasm_encoder::Instruction as I;
    for invalid in ["399", "401", "1604", "65536", "x"] {
        assert!(parse_draw_shared_capacity(invalid).is_err());
    }
    let n = parse_draw_shared_capacity("800").unwrap();
    let mut seen = [0; 3];
    assert!(matches!(
        resize_draw_shared(I::I64Const(9600), n, &mut seen),
        I::I64Const(19200)
    ));
    assert!(matches!(
        resize_draw_shared(I::I64Const(400), n, &mut seen),
        I::I64Const(800)
    ));
    assert!(matches!(
        resize_draw_shared(I::I32Const(400), n, &mut seen),
        I::I32Const(800)
    ));
    assert!(matches!(
        resize_draw_shared(I::Unreachable, n, &mut seen),
        I::Unreachable
    ));
    assert_eq!(seen, [1; 3]);
}

fn returns(args: &[Arg]) -> bool {
    args.contains(&Arg::Local1Replaced)
        || args.contains(&Arg::MissingText)
        || args.contains(&Arg::TxdLoaded)
        || args.contains(&Arg::PoolGrow)
        || args.contains(&Arg::CashWrite)
        || args.contains(&Arg::OpusFrame)
}

struct Patcher {
    imported_funcs: u32,
    types: u32,
    tls_global: u32,

    targets: HashMap<u32, usize>,
    scenario_check: Option<u32>,
    movie_preload: Option<u32>,
    pool_size: Option<u32>,
    draw_shared: Option<(u32, u16)>,
    damage_pool: Option<(u32, u16)>,
    dependency: HashMap<u32, (usize, u16)>,
    exports: Vec<(String, u32)>,
    next_func: u32,
}

impl Patcher {
    fn shift(&self) -> u32 {
        HOOKS.len() as u32
    }
}

impl Reencode for Patcher {
    type Error = anyhow::Error;

    fn function_index(&mut self, f: u32) -> Result<u32, Error<Self::Error>> {
        Ok(if f >= self.imported_funcs {
            f + self.shift()
        } else {
            f
        })
    }

    fn parse_type_section(
        &mut self,
        types: &mut wasm_encoder::TypeSection,
        section: wasmparser::TypeSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        utils::parse_type_section(self, types, section)?;

        for (_, _, args) in HOOKS {
            types.ty().function(
                vec![I64; args.len()],
                if returns(args) { vec![I64] } else { vec![] },
            );
        }
        Ok(())
    }

    fn parse_import_section(
        &mut self,
        imports: &mut wasm_encoder::ImportSection,
        section: wasmparser::ImportSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        utils::parse_import_section(self, imports, section)?;
        for (k, (name, _, _)) in HOOKS.iter().enumerate() {
            imports.import(
                "env",
                name,
                wasm_encoder::EntityType::Function(self.types + k as u32),
            );
        }
        Ok(())
    }

    fn parse_export_section(
        &mut self,
        exports: &mut wasm_encoder::ExportSection,
        section: wasmparser::ExportSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        utils::parse_export_section(self, exports, section)?;
        for (name, f) in std::mem::take(&mut self.exports) {
            exports.export(&name, wasm_encoder::ExportKind::Func, f + self.shift());
        }
        Ok(())
    }

    fn parse_function_body(
        &mut self,
        code: &mut wasm_encoder::CodeSection,
        func: wasmparser::FunctionBody<'_>,
    ) -> Result<(), Error<Self::Error>> {
        let index = self.next_func;
        self.next_func += 1;
        if let Some(&(target, n)) = self.dependency.get(&index) {
            let (_, fingerprint, replacements) = DEPENDENCY_TARGETS[target];
            if wgr_core::assets::sha256(func.as_bytes()) != fingerprint {
                return Err(Error::UserError(anyhow::anyhow!(
                    "dependency layout fingerprint mismatch"
                )));
            }
            let start = func.range().start;
            let mut reader = func.get_operators_reader()?;
            let mut f = self.new_function_with_parsed_locals(&func)?;
            let mut seen = 0;
            while !reader.eof() {
                let offset = reader.original_position() - start;
                let i = self.parse_instruction(&mut reader)?;
                let i = if let Some(&(_, expected)) =
                    replacements.iter().find(|(at, _)| *at == offset)
                {
                    seen += 1;
                    resize_dependency(i, expected, n).ok_or_else(|| {
                        Error::UserError(anyhow::anyhow!("dependency layout instruction mismatch"))
                    })?
                } else {
                    i
                };
                f.instruction(&i);
            }
            if seen != replacements.len() {
                return Err(Error::UserError(anyhow::anyhow!(
                    "dependency layout replacements missing"
                )));
            }
            code.function(&f);
            return Ok(());
        }
        if let Some((_, n)) = self.damage_pool.filter(|(target, _)| *target == index) {
            use wasm_encoder::Instruction as I;
            if wgr_core::assets::sha256(func.as_bytes()) != DAMAGE_INIT_SHA256 {
                return Err(Error::UserError(anyhow::anyhow!(
                    "damage pool initializer fingerprint mismatch"
                )));
            }
            let start = func.range().start;
            let mut f = self.new_function_with_parsed_locals(&func)?;
            let mut reader = func.get_operators_reader()?;
            let mut seen = [false; 3];
            while !reader.eof() {
                let position = reader.original_position() - start;
                let i = self.parse_instruction(&mut reader)?;
                let i = match (position, i) {
                    (521325, I::I32Const(16)) => {
                        seen[0] = true;
                        I::I32Const(i32::from(n))
                    }
                    (521330, I::I64Const(1280)) => {
                        seen[1] = true;
                        I::I64Const(i64::from(n) * DAMAGE_ITEM_BYTES)
                    }
                    (522825, I::I64Const(21489336)) => {
                        seen[2] = true;
                        extend_damage_pool(&mut f, n);
                        I::I64Const(21489336)
                    }
                    (_, other) => other,
                };
                f.instruction(&i);
            }
            if seen != [true; 3] {
                return Err(Error::UserError(anyhow::anyhow!(
                    "damage pool initializer positions mismatch"
                )));
            }
            eprintln!(
                "[patch] damage draw pool 16 -> {n} ({} bytes)",
                i64::from(n) * DAMAGE_ITEM_BYTES
            );
            code.function(&f);
            return Ok(());
        }
        if let Some((target, n)) = self.draw_shared.filter(|(target, _)| *target == index) {
            debug_assert_eq!(target, index);
            if wgr_core::assets::sha256(func.as_bytes()) != DRAW_SHARED_INIT_SHA256 {
                return Err(Error::UserError(anyhow::anyhow!(
                    "draw shared initializer fingerprint mismatch"
                )));
            }
            let mut f = self.new_function_with_parsed_locals(&func)?;
            let mut reader = func.get_operators_reader()?;
            let mut seen = [0; 3];
            while !reader.eof() {
                let i = resize_draw_shared(self.parse_instruction(&mut reader)?, n, &mut seen);
                f.instruction(&i);
            }
            if seen != [1; 3] {
                return Err(Error::UserError(anyhow::anyhow!(
                    "draw shared initializer constants mismatch"
                )));
            }
            eprintln!(
                "[patch] draw shared capacity 400 -> {n} ({} bytes)",
                u64::from(n) * 24
            );
            code.function(&f);
            return Ok(());
        }
        if Some(index) == self.scenario_check {
            use wasm_encoder::Instruction as I;
            let mut f = self.new_function_with_parsed_locals(&func)?;
            let mut reader = func.get_operators_reader()?;
            while !reader.eof() {
                let i = self.parse_instruction(&mut reader)?;
                f.instruction(if matches!(i, I::I32Const(6)) {
                    &I::I32Const(5)
                } else {
                    &i
                });
            }
            code.function(&f);
            return Ok(());
        }
        if Some(index) == self.movie_preload {
            use wasm_encoder::Instruction as I;
            let mut f = self.new_function_with_parsed_locals(&func)?;
            f.instruction(&I::I32Const(0)).instruction(&I::Return);
            let mut reader = func.get_operators_reader()?;
            while !reader.eof() {
                f.instruction(&self.parse_instruction(&mut reader)?);
            }
            code.function(&f);
            return Ok(());
        }
        let Some(&hook) = self.targets.get(&index) else {
            return utils::parse_function_body(self, code, func);
        };
        let mut f = self.new_function_with_parsed_locals(&func)?;
        use wasm_encoder::Instruction as I;
        let call = I::Call(self.imported_funcs + hook as u32);
        if HOOKS[hook].2 == [Arg::ResourceMap] {
            let mut reader = func.get_operators_reader()?;
            let mut body = Vec::new();
            while !reader.eof() {
                body.push(self.parse_instruction(&mut reader)?);
            }
            let end = body.pop();
            for i in &body {
                f.instruction(i);
            }
            f.instruction(&I::LocalGet(1)).instruction(&call);
            if let Some(e) = end {
                f.instruction(&e);
            }
            code.function(&f);
            return Ok(());
        }
        if HOOKS[hook].2 == [Arg::PoolGrow] {
            let Some(size) = self.pool_size else {
                return Err(Error::UserError(anyhow::anyhow!("GetHeapSize not found")));
            };
            f.instruction(&I::LocalGet(0))
                .instruction(&I::Call(size + self.shift()))
                .instruction(&call)
                .instruction(&I::I64Eqz);
            f.instruction(&I::If(wasm_encoder::BlockType::Empty));
            f.instruction(&I::I32Const(-1)).instruction(&I::Return);
            f.instruction(&I::End);
        } else if HOOKS[hook].2.contains(&Arg::OpusFrame) {
            for (k, wide) in [true, true, false, true, false, false]
                .into_iter()
                .enumerate()
            {
                f.instruction(&I::LocalGet(k as u32));
                if !wide {
                    f.instruction(&I::I64ExtendI32S);
                }
            }
            f.instruction(&call)
                .instruction(&I::I32WrapI64)
                .instruction(&I::Return);
        } else if HOOKS[hook].2 == [Arg::MissingText] {
            // only call out for the listed hashes: text lookups are hot
            for (label, _) in crate::host::MISSING_TEXT {
                f.instruction(&I::LocalGet(0))
                    .instruction(&I::I32Const(crate::proto::joaat(label) as i32))
                    .instruction(&I::I32Eq);
                f.instruction(&I::If(wasm_encoder::BlockType::Empty));
                f.instruction(&I::LocalGet(0))
                    .instruction(&I::I64ExtendI32U)
                    .instruction(&call)
                    .instruction(&I::Return);
                f.instruction(&I::End);
            }
        } else if HOOKS[hook].2.first() == Some(&Arg::CashWrite) {
            for k in 0..3 {
                f.instruction(&I::LocalGet(0))
                    .instruction(&I::I32Const(
                        crate::proto::joaat(&format!("SP{k}_TOTAL_CASH")) as i32,
                    ))
                    .instruction(&I::I32Eq);
                f.instruction(&I::If(wasm_encoder::BlockType::Empty));
                f.instruction(&I::LocalGet(1))
                    .instruction(&I::I64ExtendI32S)
                    .instruction(&I::GlobalGet(self.tls_global))
                    .instruction(&call)
                    .instruction(&I::I64Eqz)
                    .instruction(&I::I32Eqz);
                f.instruction(&I::If(wasm_encoder::BlockType::Empty))
                    .instruction(&I::I32Const(1))
                    .instruction(&I::Return)
                    .instruction(&I::End);
                f.instruction(&I::End);
            }
        } else if HOOKS[hook].2.first() == Some(&Arg::TxdLoaded) {
            f.instruction(&I::LocalGet(0))
                .instruction(&I::I64Const(0))
                .instruction(&call)
                .instruction(&I::Drop);
            let mut reader = func.get_operators_reader()?;
            let mut last = None;
            while !reader.eof() {
                let i = self.parse_instruction(&mut reader)?;
                if let (I::Return, Some(I::LocalGet(2))) = (&i, &last) {
                    f.instruction(&I::Drop);
                    f.instruction(&I::I64Const(0))
                        .instruction(&I::LocalGet(2))
                        .instruction(&I::I64ExtendI32U)
                        .instruction(&I::I64Const(1))
                        .instruction(&I::I64Add);
                    f.instruction(&call).instruction(&I::I32WrapI64);
                }
                f.instruction(&i);
                last = Some(i);
            }
            code.function(&f);
            return Ok(());
        } else {
            for arg in HOOKS[hook].2 {
                match arg {
                    Arg::Local0 => f.instruction(&I::LocalGet(0)),
                    Arg::TlsBase => f.instruction(&I::GlobalGet(self.tls_global)),
                    Arg::Local1Replaced => f
                        .instruction(&I::LocalGet(1))
                        .instruction(&I::I64ExtendI32U),
                    Arg::MissingText
                    | Arg::TxdLoaded
                    | Arg::PoolGrow
                    | Arg::CashWrite
                    | Arg::OpusFrame
                    | Arg::ResourceMap => unreachable!(),
                };
            }
            f.instruction(&call);
            if returns(HOOKS[hook].2) {
                f.instruction(&I::I32WrapI64);
                f.instruction(&I::LocalSet(1));
            }
        }
        let mut reader = func.get_operators_reader()?;
        while !reader.eof() {
            f.instruction(&self.parse_instruction(&mut reader)?);
        }
        code.function(&f);
        Ok(())
    }
}

pub fn is_patched(wasm: &[u8]) -> bool {
    Parser::new(0).parse_all(wasm).any(|p| match p {
        Ok(Payload::ImportSection(s)) => s
            .into_imports()
            .any(|i| i.is_ok_and(|i| i.name == HOOKS[0].0)),
        _ => false,
    })
}

pub fn patch(wasm: &[u8], wanted: &[(&str, &str)]) -> Result<Vec<u8>> {
    let (mut imported_funcs, mut types, mut tls_global) = (0u32, 0u32, None);
    let mut by_name: HashMap<String, u32> = HashMap::new();
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::TypeSection(s) => types = s.count(),
            Payload::ImportSection(s) => {
                for imp in s.into_imports() {
                    if matches!(imp?.ty, TypeRef::Func(_)) {
                        imported_funcs += 1;
                    }
                }
            }
            Payload::CustomSection(c) => {
                if let KnownCustom::Name(names) = c.as_known() {
                    for sub in names {
                        match sub? {
                            Name::Function(map) => {
                                for n in map {
                                    let n = n?;
                                    by_name.entry(n.name.to_string()).or_insert(n.index);
                                }
                            }
                            Name::Global(map) => {
                                for n in map {
                                    let n = n?;
                                    if n.name == "__tls_base" {
                                        tls_global = Some(n.index);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if by_name.contains_key(HOOKS[0].0) {
        bail!("game.wasm is already patched");
    }
    let mut targets = HashMap::new();
    for (k, (_, func, _)) in HOOKS.iter().enumerate() {
        let f = *by_name
            .get(*func)
            .with_context(|| format!("{func} not found (no name section?)"))?;
        targets.insert(f, k);
    }
    let mut exports = Vec::new();
    if let Some(&malloc) = by_name.get("emscripten_builtin_malloc") {
        exports.push(("muguet:malloc".to_string(), malloc));
    }
    for (export, func) in wanted {
        match by_name.get(*func) {
            Some(&i) => exports.push((format!("mp:{export}"), i)),
            None => eprintln!("[patch] {func} not found; multiplayer will skip it"),
        }
    }
    let mut dependency = HashMap::new();
    if let Some(n) = dependency_capacity()? {
        // A matching function alone is insufficient: the entire module must
        // match the audited layout and allocation ownership.
        anyhow::ensure!(
            wgr_core::assets::sha256(wasm) == DEPENDENCY_BUNDLE_SHA256,
            "dependency layout bundle fingerprint mismatch"
        );
        for (k, (name, _, _)) in DEPENDENCY_TARGETS.iter().enumerate() {
            dependency.insert(
                *by_name
                    .get(*name)
                    .context("dependency layout function not found")?,
                (k, n),
            );
        }
        eprintln!(
            "[patch] draw dependency capacity 512 -> {n}, tail bytes {}",
            i64::from(n) * DEPENDENCY_ITEM_BYTES
        );
    }
    let mut p = Patcher {
        imported_funcs,
        types,
        tls_global: tls_global.unwrap_or(1),
        targets,
        scenario_check: by_name.get(SCENARIO_CHECK).copied(),
        movie_preload: by_name.get(MOVIE_PRELOAD).copied(),
        pool_size: by_name
            .get("rage::sysMemGrowBuddyAllocator::GetHeapSize() const")
            .copied(),
        draw_shared: match draw_shared_capacity()? {
            Some(n) => Some((
                *by_name
                    .get(DRAW_SHARED_INIT)
                    .context("draw shared initializer not found")?,
                n,
            )),
            None => None,
        },
        damage_pool: match damage_pool_capacity()? {
            Some(n) => Some((
                *by_name
                    .get("__wasm_call_ctors")
                    .context("damage pool initializer not found")?,
                n,
            )),
            None => None,
        },
        dependency,
        exports,
        next_func: imported_funcs,
    };
    let mut module = wasm_encoder::Module::new();
    p.parse_core_module(&mut module, Parser::new(0), wasm)
        .map_err(|e| anyhow::anyhow!("patch game.wasm: {e:?}"))?;
    Ok(module.finish())
}
