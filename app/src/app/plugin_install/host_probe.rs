//! What the host this process runs on offers plugins, reported by
//! `PluginService.GetCapabilities` so that a client can choose a plugin build
//! this process can load and run.

// Only x86_64 detects a level; the tests run the rules on every architecture.
#[cfg(any(target_arch = "x86_64", test))]
use X86Feature::*;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// A CPU feature that the x86-64 psABI microarchitecture levels are made of.
#[cfg(any(target_arch = "x86_64", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum X86Feature {
    Cmpxchg16b,
    Popcnt,
    Sse3,
    Ssse3,
    Sse41,
    Sse42,
    LahfSahf,
    Avx,
    Avx2,
    Bmi1,
    Bmi2,
    F16c,
    Fma,
    Lzcnt,
    Movbe,
    Xsave,
    Avx512f,
    Avx512bw,
    Avx512cd,
    Avx512dq,
    Avx512vl,
}

/// The features each level above x86-64-v1 adds, from the x86-64 psABI.
#[cfg(any(target_arch = "x86_64", test))]
const LEVEL_FEATURES: [&[X86Feature]; 3] = [
    &[Cmpxchg16b, Popcnt, Sse3, Ssse3, Sse41, Sse42, LahfSahf],
    // The psABI lists OSXSAVE; `xsave` stands for it, as std reports it only
    // when the OS also enables the AVX state.
    &[Avx, Avx2, Bmi1, Bmi2, F16c, Fma, Lzcnt, Movbe, Xsave],
    &[Avx512f, Avx512bw, Avx512cd, Avx512dq, Avx512vl],
];

/// The x86-64 psABI level (1 to 4) of a CPU with the features `has` reports.
/// Levels are cumulative: a level counts only with all those below it.
#[cfg(any(target_arch = "x86_64", test))]
fn x86_64_level_from(has: impl Fn(X86Feature) -> bool) -> u32 {
    let above_v1 = LEVEL_FEATURES
        .iter()
        .take_while(|features| features.iter().all(|f| has(*f)))
        .count();
    1 + above_v1 as u32
}

/// The x86-64 psABI level of the CPU this process runs on; `None` off x86_64.
pub fn x86_64_level() -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    {
        static LEVEL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        Some(*LEVEL.get_or_init(|| x86_64_level_from(x86::detected)))
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        None
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::X86Feature::{self, *};
    use std::arch::is_x86_feature_detected;

    pub(super) fn detected(feature: X86Feature) -> bool {
        match feature {
            Cmpxchg16b => is_x86_feature_detected!("cmpxchg16b"),
            Popcnt => is_x86_feature_detected!("popcnt"),
            Sse3 => is_x86_feature_detected!("sse3"),
            Ssse3 => is_x86_feature_detected!("ssse3"),
            Sse41 => is_x86_feature_detected!("sse4.1"),
            Sse42 => is_x86_feature_detected!("sse4.2"),
            LahfSahf => lahf_sahf(),
            Avx => is_x86_feature_detected!("avx"),
            Avx2 => is_x86_feature_detected!("avx2"),
            Bmi1 => is_x86_feature_detected!("bmi1"),
            Bmi2 => is_x86_feature_detected!("bmi2"),
            F16c => is_x86_feature_detected!("f16c"),
            Fma => is_x86_feature_detected!("fma"),
            Lzcnt => is_x86_feature_detected!("lzcnt"),
            Movbe => is_x86_feature_detected!("movbe"),
            Xsave => is_x86_feature_detected!("xsave"),
            Avx512f => is_x86_feature_detected!("avx512f"),
            Avx512bw => is_x86_feature_detected!("avx512bw"),
            Avx512cd => is_x86_feature_detected!("avx512cd"),
            Avx512dq => is_x86_feature_detected!("avx512dq"),
            Avx512vl => is_x86_feature_detected!("avx512vl"),
        }
    }

    /// LAHF/SAHF in 64-bit mode (CPUID 0x8000_0001 ECX bit 0), which
    /// `is_x86_feature_detected!` does not know.
    fn lahf_sahf() -> bool {
        use std::arch::x86_64::__cpuid;
        // The extended leaf is read only when the CPU reports it.
        __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).ecx & 1 != 0
    }
}

/// The Toolkit libraries whose `.so.N` together make the CUDA runtime N a
/// plugin may link to. libcurand is left out: its soname does not follow the
/// Toolkit major version.
const CUDA_LIBRARIES: [&str; 4] = ["libcudart", "libcublas", "libcublasLt", "libnvrtc"];
/// Toolkit major versions probed. CUDA 11 sonames carry a minor version
/// (libcudart.so.11.0), so the range starts at 12; a Toolkit past 15 needs
/// this range extended.
const CUDA_MAJORS: std::ops::RangeInclusive<u32> = 12..=15;
/// How long a probe result is reused: a Toolkit installed later shows up
/// without a restart, while frequent calls do not load the libraries each time.
const CUDA_PROBE_TTL: Duration = Duration::from_secs(60);

/// The sonames [`loadable_cuda_libraries`] probes, and nothing else: callers
/// cannot make this process load a library of their choice.
pub fn cuda_sonames() -> Vec<String> {
    CUDA_MAJORS
        .flat_map(|major| CUDA_LIBRARIES.map(|library| format!("{library}.so.{major}")))
        .collect()
}

/// The sonames of [`cuda_sonames`] that `load` loads.
fn loadable_cuda_libraries(mut load: impl FnMut(&str) -> bool) -> Vec<String> {
    cuda_sonames().into_iter().filter(|s| load(s)).collect()
}

/// The CUDA Toolkit libraries this process can load, found the way plugins
/// are loaded (`dlopen` with the same search path); `None` off Linux.
pub async fn cuda_libraries() -> Option<Vec<String>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    // Held across the probe so that concurrent calls wait for one probe.
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::const_new(None);
    let mut cache = CACHE.lock().await;
    if let Some((at, loadable)) = cache.as_ref()
        && at.elapsed() < CUDA_PROBE_TTL
    {
        return Some(loadable.clone());
    }
    let loadable = match tokio::task::spawn_blocking(|| loadable_cuda_libraries(can_load)).await {
        Ok(loadable) => loadable,
        Err(e) => {
            tracing::warn!("probing the CUDA libraries failed: {e}");
            return None;
        }
    };
    *cache = Some((Instant::now(), loadable.clone()));
    Some(loadable)
}

/// Whether the dynamic loader loads `soname`; the library is closed again
/// right away.
fn can_load(soname: &str) -> bool {
    // SAFETY: loading runs the library's initializers. Only the fixed CUDA
    // Toolkit sonames are loaded, the libraries a CUDA plugin would load
    // into this process anyway.
    unsafe { libloading::Library::new(soname) }.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    const V2: &[X86Feature] = &[Cmpxchg16b, Popcnt, Sse3, Ssse3, Sse41, Sse42, LahfSahf];
    const V3: &[X86Feature] = &[Avx, Avx2, Bmi1, Bmi2, F16c, Fma, Lzcnt, Movbe, Xsave];
    const V4: &[X86Feature] = &[Avx512f, Avx512bw, Avx512cd, Avx512dq, Avx512vl];

    fn level_with(features: &[&[X86Feature]]) -> u32 {
        let set: HashSet<X86Feature> = features.iter().flat_map(|f| f.iter().copied()).collect();
        x86_64_level_from(|f| set.contains(&f))
    }

    #[test]
    fn each_level_needs_all_of_its_features_and_those_below() {
        assert_eq!(level_with(&[]), 1);
        assert_eq!(level_with(&[V2]), 2);
        assert_eq!(level_with(&[V2, V3]), 3);
        assert_eq!(level_with(&[V2, V3, V4]), 4);
    }

    #[test]
    fn a_missing_feature_caps_the_level_below_it() {
        for missing in V2.iter().chain(V3).chain(V4) {
            let expected = if V2.contains(missing) {
                1
            } else if V3.contains(missing) {
                2
            } else {
                3
            };
            let level = x86_64_level_from(|f| f != *missing);
            assert_eq!(level, expected, "without {missing:?}");
        }
    }

    #[test]
    fn a_higher_level_without_a_lower_one_does_not_count() {
        // AVX-512 without AVX2 is not a real CPU, but a level is cumulative.
        assert_eq!(level_with(&[V2, V4]), 2);
        assert_eq!(level_with(&[V3, V4]), 1);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn this_cpu_reports_a_level() {
        let level = x86_64_level().expect("a level on x86_64");
        assert!((1..=4).contains(&level), "{level}");
        // The test binary itself runs on this CPU, so it is at least the level it was built for.
        if cfg!(target_feature = "avx2") {
            assert!(level >= 3, "{level}");
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[test]
    fn other_architectures_report_no_level() {
        assert_eq!(x86_64_level(), None);
    }

    #[test]
    fn the_probe_tries_only_the_fixed_toolkit_libraries() {
        let tried = RefCell::new(Vec::new());
        let loaded = loadable_cuda_libraries(|soname| {
            tried.borrow_mut().push(soname.to_string());
            false
        });
        assert!(loaded.is_empty());
        let tried = tried.into_inner();
        for library in ["libcudart", "libcublas", "libcublasLt", "libnvrtc"] {
            for major in 12..=15 {
                assert!(
                    tried.contains(&format!("{library}.so.{major}")),
                    "{library} {major}"
                );
            }
        }
        assert_eq!(tried.len(), 16);
    }

    #[test]
    fn only_the_libraries_that_load_are_reported() {
        let loaded = loadable_cuda_libraries(|soname| soname.ends_with(".so.13"));
        assert_eq!(
            loaded,
            vec![
                "libcudart.so.13",
                "libcublas.so.13",
                "libcublasLt.so.13",
                "libnvrtc.so.13"
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_probes_with_the_dynamic_loader() {
        let reported = infra_utils::infra::test::TEST_RUNTIME
            .block_on(cuda_libraries())
            .expect("probed on Linux");
        let known = cuda_sonames();
        assert!(reported.iter().all(|s| known.contains(s)), "{reported:?}");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn other_systems_are_not_probed() {
        assert_eq!(
            infra_utils::infra::test::TEST_RUNTIME.block_on(cuda_libraries()),
            None
        );
    }
}
