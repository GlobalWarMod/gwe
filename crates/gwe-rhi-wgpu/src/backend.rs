//! Backend selection happens before instance and surface creation.

/// Startup preference. Auto keeps wgpu's platform defaults. Explicit
/// choices restrict the instance to one API, including offscreen rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderBackend {
    #[default]
    Auto,
    Vulkan,
    Dx12,
}

impl RenderBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::Dx12 => "dx12",
        }
    }

    pub(super) fn descriptor(self) -> Result<wgpu::InstanceDescriptor, String> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = match self {
            Self::Auto => return Ok(desc),
            Self::Vulkan => wgpu::Backends::VULKAN,
            Self::Dx12 => wgpu::Backends::DX12,
        };
        if !wgpu::Instance::enabled_backend_features().contains(desc.backends) {
            return Err(format!(
                "r_backend={} is not available in this build on {} (try --backend auto)",
                self.as_str(),
                std::env::consts::OS
            ));
        }
        Ok(desc)
    }
}

impl std::str::FromStr for RenderBackend {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "vulkan" => Ok(Self::Vulkan),
            "dx12" => Ok(Self::Dx12),
            _ => Err(format!(
                "invalid backend '{value}' (expected auto|vulkan|dx12)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_keeps_platform_defaults_and_explicit_choices_never_fall_back() {
        let auto = RenderBackend::default();
        assert_eq!(auto, RenderBackend::Auto);
        assert_eq!(
            auto.descriptor().unwrap().backends,
            wgpu::InstanceDescriptor::new_without_display_handle().backends
        );
        for (api, mask) in [
            (RenderBackend::Vulkan, wgpu::Backends::VULKAN),
            (RenderBackend::Dx12, wgpu::Backends::DX12),
        ] {
            if wgpu::Instance::enabled_backend_features().contains(mask) {
                assert_eq!(api.descriptor().unwrap().backends, mask);
            } else {
                assert!(api.descriptor().is_err());
            }
        }
    }

    #[test]
    fn canonical_backend_names_and_bad_values() {
        for api in [
            RenderBackend::Auto,
            RenderBackend::Vulkan,
            RenderBackend::Dx12,
        ] {
            assert_eq!(api.as_str().parse(), Ok(api));
        }
        assert_eq!(" DX12 ".parse(), Ok(RenderBackend::Dx12));
        for value in ["", "dx11", "vulkan,dx12", "--play"] {
            assert!(value.parse::<RenderBackend>().is_err());
        }
    }
}
