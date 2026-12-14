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

pub const VERSION: u32 = 11;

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
        exports,
        next_func: imported_funcs,
    };
    let mut module = wasm_encoder::Module::new();
    p.parse_core_module(&mut module, Parser::new(0), wasm)
        .map_err(|e| anyhow::anyhow!("patch game.wasm: {e:?}"))?;
    Ok(module.finish())
}
