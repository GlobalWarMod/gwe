use wgpu::{Backend, Features, Limits};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Profile {
    #[default]
    Off = 0,
    Performance = 1,
    Quality = 2,
    Experimental = 3,
}

impl Profile {
    pub(super) fn resolve(value: Option<u32>, fallback: impl FnOnce() -> Self) -> Self {
        match value {
            None => fallback(),
            Some(1) => Self::Performance,
            Some(2) => Self::Quality,
            Some(3) => Self::Experimental,
            Some(_) => Self::Off,
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "performance" => Some(Self::Performance),
            "quality" => Some(Self::Quality),
            "experimental" => Some(Self::Experimental),
            _ => None,
        }
    }

    pub(super) fn requested() -> Self {
        let Some(value) = std::env::var_os("GWE_RT_PROFILE") else {
            return Self::Off;
        };
        Self::parse(&value.to_string_lossy()).unwrap_or_else(|| {
            eprintln!("Unknown GWE_RT_PROFILE={value:?}, using off");
            Self::Off
        })
    }

    pub(super) fn supported(
        self,
        backend: Backend,
        features: Features,
        limits: &Limits,
    ) -> Result<bool, &'static str> {
        if self == Self::Off {
            return Ok(false);
        }
        if backend != Backend::Vulkan {
            return Err("requires Vulkan");
        }
        if !features.contains(Features::EXPERIMENTAL_RAY_QUERY) {
            return Err("adapter lacks ray queries");
        }
        if limits.max_blas_geometry_count == 0
            || limits.max_blas_primitive_count == 0
            || limits.max_tlas_instance_count == 0
            || limits.max_acceleration_structures_per_shader_stage == 0
        {
            return Err("missing acceleration structure limits");
        }
        Ok(true)
    }

    pub(super) fn open<T, E: std::fmt::Display>(
        self,
        mut attempt: impl FnMut(Self) -> Result<T, E>,
    ) -> Result<T, E> {
        match attempt(self) {
            Err(error) if self != Self::Off => {
                eprintln!("RT profile {self:?} failed ({error}), retrying with RT off");
                // Each device request needs a fresh adapter.
                attempt(Self::Off)
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_profile_including_off_overrides_environment() {
        for p in [
            Profile::Off,
            Profile::Performance,
            Profile::Quality,
            Profile::Experimental,
        ] {
            assert_eq!(
                Profile::resolve(Some(p as u32), || panic!("unexpected env read")),
                p
            );
        }
        assert_eq!(
            Profile::resolve(None, || Profile::Quality),
            Profile::Quality
        );
        assert_eq!(Profile::resolve(Some(4), || Profile::Quality), Profile::Off);
    }

    #[test]
    fn profiles_require_vulkan_queries_and_limits() {
        let limits = Limits::default().using_minimum_supported_acceleration_structure_values();
        let query = Features::EXPERIMENTAL_RAY_QUERY;
        assert_eq!(Profile::parse("off"), Some(Profile::Off));
        assert_eq!(Profile::parse("other"), None);
        assert_eq!(
            Profile::Off.supported(Backend::Vulkan, query, &limits),
            Ok(false)
        );
        for (name, profile) in [
            ("performance", Profile::Performance),
            (" Quality ", Profile::Quality),
            ("experimental", Profile::Experimental),
        ] {
            assert_eq!(Profile::parse(name), Some(profile));
            assert_eq!(profile.supported(Backend::Vulkan, query, &limits), Ok(true));
            assert!(profile.supported(Backend::Dx12, query, &limits).is_err());
            assert!(
                profile
                    .supported(Backend::Vulkan, Features::empty(), &limits)
                    .is_err()
            );
            assert!(
                profile
                    .supported(Backend::Vulkan, query, &Limits::default())
                    .is_err()
            );
        }
    }

    #[test]
    fn retry_once_without_rt() {
        let mut attempts = Vec::new();
        let result = Profile::Quality.open(|profile| {
            attempts.push(profile);
            if profile == Profile::Off {
                Ok(42)
            } else {
                Err("device")
            }
        });
        assert_eq!(result, Ok(42));
        assert_eq!(attempts, [Profile::Quality, Profile::Off]);
        let mut count = 0;
        let result = Profile::Off.open(|_| {
            count += 1;
            Err::<(), _>("base")
        });
        assert_eq!(result, Err("base"));
        assert_eq!(count, 1);
    }
}
