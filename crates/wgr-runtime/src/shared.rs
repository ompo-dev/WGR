//! Bounds-checked shared guest memory; normal Rust loads would race with Wasm.
use anyhow::{Context, Result, ensure};
use std::{
    sync::atomic::{AtomicU8, AtomicU32, Ordering},
    time::Duration,
};
use wasmtime::{Engine, MemoryTypeBuilder, SharedMemory, WaitResult};
#[derive(Clone)]
pub struct GuestMemory {
    inner: SharedMemory,
}
impl GuestMemory {
    pub fn new64(
        engine: &Engine,
        minimum_pages: u64,
        maximum_pages: u64,
        budget_bytes: u64,
    ) -> Result<Self> {
        ensure!(
            minimum_pages
                .checked_mul(65536)
                .is_some_and(|n| n <= budget_bytes),
            "Memória mínima excede o orçamento"
        );
        let maximum_pages = maximum_pages.min(budget_bytes / 65536);
        ensure!(maximum_pages >= minimum_pages, "Limite de memória inválido");
        let ty = MemoryTypeBuilder::new()
            .memory64(true)
            .shared(true)
            .min(minimum_pages)
            .max(Some(maximum_pages))
            .build()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let inner = SharedMemory::new(engine, ty).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(Self { inner })
    }
    pub fn shared(&self) -> SharedMemory {
        self.inner.clone()
    }
    pub fn len(&self) -> usize {
        self.inner.data_size()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn range(&self, address: u64, length: usize) -> Result<usize> {
        let start = usize::try_from(address).context("Endereço fora do host")?;
        ensure!(
            start
                .checked_add(length)
                .is_some_and(|end| end <= self.len()),
            "Acesso fora da memória do port"
        );
        Ok(start)
    }
    fn word(&self, address: u64) -> Result<&AtomicU32> {
        ensure!(address.is_multiple_of(4), "Word compartilhada desalinhada");
        let start = self.range(address, 4)?;
        // The shared base is page-aligned and never moves. This reference is
        // bounded by the SharedMemory owner and the checked four-byte region.
        Ok(unsafe {
            AtomicU32::from_ptr(
                self.inner
                    .data()
                    .as_ptr()
                    .cast::<u8>()
                    .add(start)
                    .cast_mut()
                    .cast(),
            )
        })
    }
    pub fn load_u32(&self, address: u64) -> Result<u32> {
        Ok(u32::from_le(self.word(address)?.load(Ordering::Acquire)))
    }
    /// Read a bounded, aligned word span into caller-owned reusable storage.
    /// Atomic loads remain necessary for shared memory; range validation is
    /// performed once rather than once per word.
    pub(crate) fn load_words_into(
        &self,
        address: u64,
        count: usize,
        words: &mut Vec<u32>,
    ) -> Result<()> {
        ensure!(address.is_multiple_of(4), "Word compartilhada desalinhada");
        ensure!(count <= 32768, "Comando GPU excede 128 KiB");
        let start = self.range(address, count * 4)?;
        let data = self.inner.data();
        words.clear();
        words.extend((0..count).map(|i| {
            let cell =
                unsafe { AtomicU32::from_ptr(data.as_ptr().add(start + i * 4).cast_mut().cast()) };
            u32::from_le(cell.load(Ordering::Acquire))
        }));
        Ok(())
    }
    pub fn store_u32(&self, address: u64, value: u32) -> Result<()> {
        self.word(address)?.store(value.to_le(), Ordering::Release);
        Ok(())
    }
    /// Reivindica um slot sem disputar sua execução com outro consumidor.
    pub fn compare_exchange_u32(&self, address: u64, current: u32, new: u32) -> Result<bool> {
        Ok(self
            .word(address)?
            .compare_exchange(
                current.to_le(),
                new.to_le(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok())
    }
    pub fn add_u32(&self, address: u64, value: u32) -> Result<()> {
        let _ = self
            .word(address)?
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Some(u32::from_le(old).wrapping_add(value).to_le())
            });
        Ok(())
    }
    pub fn read(&self, address: u64, length: usize) -> Result<Vec<u8>> {
        ensure!(
            length <= 16 * 1024 * 1024,
            "Uma cópia do host excede 16 MiB"
        );
        let start = self.range(address, length)?;
        Ok(self.inner.data()[start..start + length]
            .iter()
            .map(|cell| unsafe { AtomicU8::from_ptr(cell.get()) }.load(Ordering::Relaxed))
            .collect())
    }
    pub fn write(&self, address: u64, bytes: &[u8]) -> Result<()> {
        let start = self.range(address, bytes.len())?;
        for (cell, byte) in self.inner.data()[start..start + bytes.len()]
            .iter()
            .zip(bytes)
        {
            unsafe { AtomicU8::from_ptr(cell.get()) }.store(*byte, Ordering::Relaxed);
        }
        Ok(())
    }
    pub fn c_string(&self, address: u64, maximum: usize) -> Result<String> {
        ensure!(maximum <= 65536, "Limite de string inválido");
        let start = self.range(address, 1)?;
        let end = self.len().min(start.saturating_add(maximum));
        let mut bytes = Vec::with_capacity(128.min(end - start));
        for cell in &self.inner.data()[start..end] {
            let byte = unsafe { AtomicU8::from_ptr(cell.get()) }.load(Ordering::Relaxed);
            if byte == 0 {
                return String::from_utf8(bytes).context("String UTF-8 inválida");
            }
            bytes.push(byte);
        }
        anyhow::bail!("String do port sem terminador dentro do limite")
    }
    pub fn wait32(&self, address: u64, expected: u32, timeout: Duration) -> Result<WaitResult> {
        self.word(address)?;
        self.inner
            .atomic_wait32(address, expected, Some(timeout))
            .map_err(|e| anyhow::anyhow!(e.to_string()))
    }
    pub fn notify(&self, address: u64) -> Result<()> {
        self.word(address)?;
        self.inner
            .atomic_notify(address, u32::MAX)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bulk_words_reject_bad_ranges_without_changing_output() {
        let runtime = crate::NativeRuntime::new().unwrap();
        let memory = GuestMemory::new64(&runtime.engine, 1, 1, 65536).unwrap();
        let mut words = vec![42];
        for (address, count) in [(1, 1), (65532, 2), (0, 32769), (u64::MAX - 3, 1)] {
            assert!(memory.load_words_into(address, count, &mut words).is_err());
            assert_eq!(words, [42]);
        }
        memory.store_u32(65532, 7).unwrap();
        memory.load_words_into(65532, 1, &mut words).unwrap();
        assert_eq!(words, [7]);
    }

    #[test]
    #[ignore = "microbenchmark A/B; execute em release sem outros compiladores"]
    fn benchmark_word_decode() {
        use std::{hint::black_box, time::Instant};
        let runtime = crate::NativeRuntime::new().unwrap();
        let memory = GuestMemory::new64(&runtime.engine, 1, 1, 65536).unwrap();
        for i in 0..4096 {
            memory.store_u32(i * 4, i as u32).unwrap();
        }
        for count in [4usize, 32, 256, 4096] {
            let iterations = 1_048_576 / count;
            let mut old = vec![];
            let mut new = vec![];
            let mut scratch = Vec::new();
            for round in 0..7 {
                for variant in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    for _ in 0..iterations {
                        let address = black_box(0u64);
                        let count = black_box(count);
                        if variant == 0 {
                            let words = (0..count)
                                .map(|i| memory.load_u32(address + (i * 4) as u64))
                                .collect::<Result<Vec<_>>>()
                                .unwrap();
                            black_box(&words);
                        } else {
                            memory
                                .load_words_into(address, count, &mut scratch)
                                .unwrap();
                            black_box(&scratch);
                        }
                    }
                    (if variant == 0 { &mut old } else { &mut new })
                        .push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
            old.sort_by(f64::total_cmp);
            new.sort_by(f64::total_cmp);
            assert_eq!(scratch, (0..count as u32).collect::<Vec<_>>());
            println!(
                "word_decode count={count} iterations={iterations} old_ms={:.3} new_ms={:.3} speedup={:.2}",
                old[3],
                new[3],
                old[3] / new[3]
            );
        }
    }
    #[test]
    fn native_threads_share_one_memory64() {
        let runtime = crate::NativeRuntime::new().unwrap();
        let memory = GuestMemory::new64(&runtime.engine, 1, 1, 65536).unwrap();
        let mut threads = vec![];
        for _ in 0..4 {
            let memory = memory.clone();
            threads.push(std::thread::spawn(move || {
                for _ in 0..1000 {
                    memory.add_u32(0, 1).unwrap();
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(memory.load_u32(0).unwrap(), 4000);
        assert!(memory.compare_exchange_u32(0, 4000, 7).unwrap());
        assert!(!memory.compare_exchange_u32(0, 4000, 8).unwrap());
        memory.store_u32(0, 4000).unwrap();
        assert!(memory.compare_exchange_u32(1, 0, 1).is_err());
        assert!(memory.store_u32(1, 7).is_err());
        assert!(memory.read(65535, 2).is_err());
        memory.write(24, &[3, 4, 5]).unwrap();
        assert_eq!(memory.read(24, 3).unwrap(), [3, 4, 5]);
        let bytes=wat::parse_str("(module (import \"env\" \"memory\" (memory i64 1 1 shared)) (func (export \"add\") (param i32) (result i32) i64.const 0 local.get 0 i32.atomic.rmw.add))").unwrap();
        let module = runtime.compile(&bytes).unwrap();
        let mut store = wasmtime::Store::new(&runtime.engine, ());
        store.set_epoch_deadline(1);
        let instance =
            wasmtime::Instance::new(&mut store, &module.module, &[memory.shared().into()]).unwrap();
        let add = instance
            .get_typed_func::<i32, i32>(&mut store, "add")
            .unwrap();
        assert_eq!(add.call(&mut store, 7).unwrap(), 4000);
        assert_eq!(memory.load_u32(0).unwrap(), 4007);
    }
}
