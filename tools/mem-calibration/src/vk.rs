//! Minimal Vulkan compute context on the NVIDIA device (ash).
use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use std::ffi::{CStr, CString};

pub struct Gpu {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub pdev: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub qfam: u32,
    pub dbg: ash::ext::debug_utils::Device,
    pub mem_props: vk::PhysicalDeviceMemoryProperties,
    pub props: vk::PhysicalDeviceProperties,
    pub sm_count: u32,
    pub warps_per_sm: u32,
    pub cmd_pool: vk::CommandPool,
    pub desc_pool: vk::DescriptorPool,
    pub fence: vk::Fence,
    /// Number of vkQueueSubmit calls made so far (GPU Trace triggers count submits).
    pub submits: u32,
    /// `MEMCAL_EXEC_PROPS=<dir>`: pipelines are created with VK_KHR_pipeline_executable_properties
    /// capture flags and their statistics / internal representations are written to <dir> (debug only;
    /// measured runs never set it).
    pub exec_props_dir: Option<std::path::PathBuf>,
    /// VK_KHR_pipeline_executable_properties enabled: pipelines report their register count
    /// (statistics capture only; it does not change the compiled code).
    pub exec_props: bool,
}

#[allow(dead_code)]
pub struct Buffer {
    pub buf: vk::Buffer,
    pub mem: vk::DeviceMemory,
    pub size: u64,
    pub ptr: *mut u8,
}

#[allow(dead_code)]
pub struct Image {
    pub img: vk::Image,
    pub mem: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub width: u32,
    pub height: u32,
    pub format: vk::Format,
    pub bytes: u64,
}

#[allow(dead_code)]
pub struct Pipeline {
    pub pipeline: vk::Pipeline,
    pub layout: vk::PipelineLayout,
    pub set_layout: vk::DescriptorSetLayout,
    pub name: String,
    /// Registers per thread (pipeline executable statistics), when available.
    pub regs: Option<u32>,
}

pub enum Bind<'a> {
    Storage(&'a Buffer, u64, u64),
    Uniform(&'a Buffer, u64, u64),
    Sampled(&'a Image, vk::Sampler),
    StorageImage(&'a Image),
}

impl Gpu {
    pub fn new() -> Result<Gpu> {
        unsafe {
            let entry = ash::Entry::load().context("loading the Vulkan loader")?;
            let app_name = CString::new("memcal")?;
            let app = vk::ApplicationInfo::default()
                .application_name(&app_name)
                .application_version(1)
                .engine_name(&app_name)
                .api_version(vk::API_VERSION_1_3);
            let exts = [ash::ext::debug_utils::NAME.as_ptr()];
            let instance = entry
                .create_instance(&vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&exts), None)
                .context("vkCreateInstance")?;
            // Pick the NVIDIA device explicitly (the machine also has an Intel iGPU).
            let pdevs = instance.enumerate_physical_devices()?;
            let pdev = pdevs
                .iter()
                .copied()
                .find(|&p| instance.get_physical_device_properties(p).vendor_id == 0x10DE)
                .ok_or_else(|| anyhow!("no NVIDIA Vulkan device found"))?;
            let props = instance.get_physical_device_properties(pdev);
            let mut smp = vk::PhysicalDeviceShaderSMBuiltinsPropertiesNV::default();
            let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut smp);
            instance.get_physical_device_properties2(pdev, &mut p2);
            let (sm_count, warps_per_sm) = (smp.shader_sm_count, smp.shader_warps_per_sm);
            let qfams = instance.get_physical_device_queue_family_properties(pdev);
            // Graphics+compute family, the queue real renderers use.
            let qfam = qfams
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE))
                .ok_or_else(|| anyhow!("no graphics+compute queue"))? as u32;
            if qfams[qfam as usize].timestamp_valid_bits == 0 {
                bail!("queue has no timestamps");
            }
            let exec_props_dir = std::env::var_os("MEMCAL_EXEC_PROPS").map(std::path::PathBuf::from);
            let mut dev_exts = vec![ash::khr::shader_clock::NAME.as_ptr(), ash::nv::shader_sm_builtins::NAME.as_ptr()];
            let has_ext = |n: &CStr| {
                instance.enumerate_device_extension_properties(pdev).unwrap_or_default().iter().any(|e| CStr::from_ptr(e.extension_name.as_ptr()) == n)
            };
            let exec_props = has_ext(ash::khr::pipeline_executable_properties::NAME);
            if exec_props {
                dev_exts.push(ash::khr::pipeline_executable_properties::NAME.as_ptr());
            }
            let mut clock = vk::PhysicalDeviceShaderClockFeaturesKHR::default().shader_subgroup_clock(true);
            let mut smb = vk::PhysicalDeviceShaderSMBuiltinsFeaturesNV::default().shader_sm_builtins(true);
            let mut pex = vk::PhysicalDevicePipelineExecutablePropertiesFeaturesKHR::default().pipeline_executable_info(exec_props);
            let feats = vk::PhysicalDeviceFeatures::default().shader_int64(true).shader_float64(true);
            let mut f2 = vk::PhysicalDeviceFeatures2::default().features(feats).push_next(&mut clock).push_next(&mut smb).push_next(&mut pex);
            let prio = [1.0f32];
            let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qfam).queue_priorities(&prio)];
            let device = instance
                .create_device(
                    pdev,
                    &vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(&dev_exts).push_next(&mut f2),
                    None,
                )
                .context("vkCreateDevice (needs VK_KHR_shader_clock + VK_NV_shader_sm_builtins)")?;
            let queue = device.get_device_queue(qfam, 0);
            let dbg = ash::ext::debug_utils::Device::new(&instance, &device);
            let mem_props = instance.get_physical_device_memory_properties(pdev);
            let cmd_pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(qfam).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 4096 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 256 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 512 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_IMAGE, descriptor_count: 256 },
            ];
            let desc_pool = device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(2048).pool_sizes(&sizes), None)?;
            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            Ok(Gpu {
                _entry: entry,
                instance,
                pdev,
                device,
                queue,
                qfam,
                dbg,
                mem_props,
                props,
                sm_count,
                warps_per_sm,
                cmd_pool,
                desc_pool,
                fence,
                submits: 0,
                exec_props_dir,
                exec_props,
            })
        }
    }

    pub fn device_name(&self) -> String {
        unsafe { CStr::from_ptr(self.props.device_name.as_ptr()).to_string_lossy().into_owned() }
    }

    /// NVIDIA packs the driver version as 10.8.8.6 bits.
    pub fn driver_version(&self) -> String {
        let v = self.props.driver_version;
        format!("{}.{:02}", (v >> 22) & 0x3ff, (v >> 14) & 0xff)
    }

    fn mem_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Result<u32> {
        (0..self.mem_props.memory_type_count)
            .find(|&i| bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(want))
            .ok_or_else(|| anyhow!("no memory type with {want:?}"))
    }

    pub fn buffer(&self, size: u64, usage: vk::BufferUsageFlags, host: bool, name: &str) -> Result<Buffer> {
        unsafe {
            let buf = self.device.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let req = self.device.get_buffer_memory_requirements(buf);
            let flags = if host {
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
            } else {
                vk::MemoryPropertyFlags::DEVICE_LOCAL
            };
            let mem = self
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(self.mem_type(req.memory_type_bits, flags)?),
                    None,
                )
                .with_context(|| format!("allocating {size} B for {name}"))?;
            self.device.bind_buffer_memory(buf, mem, 0)?;
            let ptr = if host { self.device.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8 } else { std::ptr::null_mut() };
            self.name(buf, name);
            Ok(Buffer { buf, mem, size, ptr })
        }
    }

    pub fn image(&self, w: u32, h: u32, format: vk::Format, usage: vk::ImageUsageFlags, name: &str) -> Result<Image> {
        unsafe {
            let img = self.device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let req = self.device.get_image_memory_requirements(img);
            let mem = self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(self.mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?),
                None,
            )?;
            self.device.bind_image_memory(img, mem, 0)?;
            let view = self.device.create_image_view(
                &vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(color_range()),
                None,
            )?;
            self.name(img, name);
            Ok(Image { img, mem, view, width: w, height: h, format, bytes: req.size })
        }
    }

    pub fn sampler(&self, filter: vk::Filter) -> Result<vk::Sampler> {
        unsafe {
            Ok(self.device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::REPEAT)
                    .address_mode_v(vk::SamplerAddressMode::REPEAT)
                    .address_mode_w(vk::SamplerAddressMode::REPEAT)
                    .max_lod(0.0),
                None,
            )?)
        }
    }

    pub fn format_features(&self, f: vk::Format) -> vk::FormatFeatureFlags {
        unsafe { self.instance.get_physical_device_format_properties(self.pdev, f).optimal_tiling_features }
    }

    pub fn name<H: vk::Handle>(&self, h: H, name: &str) {
        let n = CString::new(name).unwrap_or_default();
        unsafe {
            let _ = self.dbg.set_debug_utils_object_name(&vk::DebugUtilsObjectNameInfoEXT::default().object_handle(h).object_name(&n));
        }
    }

    /// Compute pipeline from SPIR-V bytes; `bindings` = (binding, type).
    pub fn pipeline(&self, name: &str, spv: &[u8], bindings: &[(u32, vk::DescriptorType)]) -> Result<Pipeline> {
        unsafe {
            let code = ash::util::read_spv(&mut std::io::Cursor::new(spv))?;
            let module = self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let b: Vec<_> = bindings
                .iter()
                .map(|&(i, t)| {
                    vk::DescriptorSetLayoutBinding::default().binding(i).descriptor_type(t).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE)
                })
                .collect();
            let set_layout = self.device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&b), None)?;
            let pcr = [vk::PushConstantRange { stage_flags: vk::ShaderStageFlags::COMPUTE, offset: 0, size: 32 }];
            let sls = [set_layout];
            let layout = self.device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&sls).push_constant_ranges(&pcr), None)?;
            let entry = CString::new("main")?;
            let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(&entry);
            let flags = if self.exec_props_dir.is_some() {
                vk::PipelineCreateFlags::CAPTURE_STATISTICS_KHR | vk::PipelineCreateFlags::CAPTURE_INTERNAL_REPRESENTATIONS_KHR
            } else if self.exec_props {
                vk::PipelineCreateFlags::CAPTURE_STATISTICS_KHR
            } else {
                vk::PipelineCreateFlags::empty()
            };
            // Debug (MEMCAL_EXEC_PROPS): a private pipeline cache per pipeline, its blob written next to the stats.
            let cache = if self.exec_props_dir.is_some() { self.device.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None)? } else { vk::PipelineCache::null() };
            let pipeline = self
                .device
                .create_compute_pipelines(cache, &[vk::ComputePipelineCreateInfo::default().flags(flags).stage(stage).layout(layout)], None)
                .map_err(|(_, e)| anyhow!("pipeline {name}: {e}"))?[0];
            if let (Some(dir), false) = (&self.exec_props_dir, cache == vk::PipelineCache::null()) {
                if let Ok(data) = self.device.get_pipeline_cache_data(cache) {
                    let _ = std::fs::create_dir_all(dir);
                    let _ = std::fs::write(dir.join(format!("{name}.cache.bin")), data);
                }
                self.device.destroy_pipeline_cache(cache, None);
            }
            self.device.destroy_shader_module(module, None);
            if let Some(dir) = &self.exec_props_dir {
                if let Err(e) = self.dump_exec_props(pipeline, name, dir) {
                    eprintln!("pipeline {name}: executable properties: {e}");
                }
            }
            self.name(pipeline, name);
            let regs = if self.exec_props { self.register_count(pipeline) } else { None };
            Ok(Pipeline { pipeline, layout, set_layout, name: name.to_string(), regs })
        }
    }

    fn register_count(&self, pipeline: vk::Pipeline) -> Option<u32> {
        unsafe {
            let ext = ash::khr::pipeline_executable_properties::Device::new(&self.instance, &self.device);
            let ei = vk::PipelineExecutableInfoKHR::default().pipeline(pipeline).executable_index(0);
            let stats = ext.get_pipeline_executable_statistics(&ei).ok()?;
            stats
                .iter()
                .find(|s| CStr::from_ptr(s.name.as_ptr()).to_string_lossy() == "Register Count")
                .map(|s| match s.format {
                    vk::PipelineExecutableStatisticFormatKHR::INT64 => s.value.i64 as u32,
                    _ => s.value.u64 as u32,
                })
        }
    }

    /// Writes the pipeline's executable statistics and internal representations (debug).
    fn dump_exec_props(&self, pipeline: vk::Pipeline, name: &str, dir: &std::path::Path) -> Result<()> {
        unsafe {
            let ext = ash::khr::pipeline_executable_properties::Device::new(&self.instance, &self.device);
            let pinfo = vk::PipelineInfoKHR::default().pipeline(pipeline);
            let execs = ext.get_pipeline_executable_properties(&pinfo)?;
            std::fs::create_dir_all(dir)?;
            let mut out = String::new();
            for (i, e) in execs.iter().enumerate() {
                let s = |a: &[std::ffi::c_char]| CStr::from_ptr(a.as_ptr()).to_string_lossy().into_owned();
                out += &format!("executable {i}: {} ({}) subgroup {}\n", s(&e.name), s(&e.description), e.subgroup_size);
                let ei = vk::PipelineExecutableInfoKHR::default().pipeline(pipeline).executable_index(i as u32);
                for st in ext.get_pipeline_executable_statistics(&ei)? {
                    let v = match st.format {
                        vk::PipelineExecutableStatisticFormatKHR::BOOL32 => format!("{}", st.value.b32),
                        vk::PipelineExecutableStatisticFormatKHR::INT64 => format!("{}", st.value.i64),
                        vk::PipelineExecutableStatisticFormatKHR::UINT64 => format!("{}", st.value.u64),
                        _ => format!("{}", st.value.f64),
                    };
                    out += &format!("  stat {} = {v}  ({})\n", s(&st.name), s(&st.description));
                }
                // ash's wrapper only sizes the representations; fill them through the raw entry point.
                let fp = ext.fp().get_pipeline_executable_internal_representations_khr;
                let mut n = 0u32;
                fp(self.device.handle(), &ei, &mut n, std::ptr::null_mut()).result()?;
                let mut reps = vec![vk::PipelineExecutableInternalRepresentationKHR::default(); n as usize];
                fp(self.device.handle(), &ei, &mut n, reps.as_mut_ptr()).result()?;
                let mut bufs: Vec<Vec<u8>> = reps.iter().map(|r| vec![0u8; r.data_size]).collect();
                for (r, b) in reps.iter_mut().zip(bufs.iter_mut()) {
                    r.p_data = b.as_mut_ptr().cast();
                }
                fp(self.device.handle(), &ei, &mut n, reps.as_mut_ptr()).result()?;
                for (r, b) in reps.iter().zip(&bufs) {
                    out += &format!("  representation {} ({}), text {}, {} bytes\n", s(&r.name), s(&r.description), r.is_text, b.len());
                    if r.is_text != 0 {
                        out += &String::from_utf8_lossy(b);
                        out += "\n";
                    }
                }
            }
            std::fs::write(dir.join(format!("{name}.txt")), out)?;
            Ok(())
        }
    }

    pub fn set(&self, p: &Pipeline, binds: &[(u32, Bind)]) -> Result<vk::DescriptorSet> {
        unsafe {
            let sls = [p.set_layout];
            let set = self.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.desc_pool).set_layouts(&sls))?[0];
            let mut bufs = Vec::new();
            let mut imgs = Vec::new();
            for (_, b) in binds {
                match b {
                    Bind::Storage(buf, off, range) | Bind::Uniform(buf, off, range) => {
                        bufs.push([vk::DescriptorBufferInfo { buffer: buf.buf, offset: *off, range: *range }])
                    }
                    Bind::Sampled(img, s) => imgs.push([vk::DescriptorImageInfo {
                        sampler: *s,
                        image_view: img.view,
                        image_layout: vk::ImageLayout::GENERAL,
                    }]),
                    Bind::StorageImage(img) => imgs.push([vk::DescriptorImageInfo {
                        sampler: vk::Sampler::null(),
                        image_view: img.view,
                        image_layout: vk::ImageLayout::GENERAL,
                    }]),
                }
            }
            let (mut bi, mut ii) = (0, 0);
            let mut writes = Vec::new();
            for (binding, b) in binds {
                let w = vk::WriteDescriptorSet::default().dst_set(set).dst_binding(*binding);
                writes.push(match b {
                    Bind::Storage(..) => {
                        bi += 1;
                        w.descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bufs[bi - 1])
                    }
                    Bind::Uniform(..) => {
                        bi += 1;
                        w.descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&bufs[bi - 1])
                    }
                    Bind::Sampled(..) => {
                        ii += 1;
                        w.descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&imgs[ii - 1])
                    }
                    Bind::StorageImage(..) => {
                        ii += 1;
                        w.descriptor_type(vk::DescriptorType::STORAGE_IMAGE).image_info(&imgs[ii - 1])
                    }
                });
            }
            self.device.update_descriptor_sets(&writes, &[]);
            Ok(set)
        }
    }

    pub fn begin(&self) -> Result<vk::CommandBuffer> {
        unsafe {
            let cb = self.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default().command_pool(self.cmd_pool).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1),
            )?[0];
            self.device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            Ok(cb)
        }
    }

    /// Ends, submits (one vkQueueSubmit) and waits.
    pub fn submit_wait(&mut self, cb: vk::CommandBuffer) -> Result<()> {
        unsafe {
            self.device.end_command_buffer(cb)?;
            let cbs = [cb];
            self.device.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], self.fence)?;
            self.submits += 1;
            self.device.wait_for_fences(&[self.fence], true, u64::MAX).context("waiting for the GPU (device lost?)")?;
            self.device.reset_fences(&[self.fence])?;
            self.device.free_command_buffers(self.cmd_pool, &cbs);
            Ok(())
        }
    }

    pub fn dispatch(&self, cb: vk::CommandBuffer, p: &Pipeline, set: vk::DescriptorSet, pc: &[u32], groups: u32) {
        unsafe {
            self.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, p.pipeline);
            self.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, p.layout, 0, &[set], &[]);
            let mut words = [0u32; 8];
            words[..pc.len()].copy_from_slice(pc);
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            self.device.cmd_push_constants(cb, p.layout, vk::ShaderStageFlags::COMPUTE, 0, &bytes);
            self.device.cmd_dispatch(cb, groups, 1, 1);
        }
    }

    /// Full compute->compute + transfer memory/execution barrier.
    pub fn barrier(&self, cb: vk::CommandBuffer) {
        unsafe {
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::UNIFORM_READ)];
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        }
    }

    pub fn to_general(&self, cb: vk::CommandBuffer, img: &Image) {
        unsafe {
            let b = [vk::ImageMemoryBarrier::default()
                .image(img.img)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_WRITE)
                .subresource_range(color_range())];
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &b,
            );
        }
    }

    pub fn label_begin(&self, cb: vk::CommandBuffer, text: &str) {
        let n = CString::new(text).unwrap_or_default();
        unsafe { self.dbg.cmd_begin_debug_utils_label(cb, &vk::DebugUtilsLabelEXT::default().label_name(&n)) }
    }

    pub fn label_end(&self, cb: vk::CommandBuffer) {
        unsafe { self.dbg.cmd_end_debug_utils_label(cb) }
    }
}

pub fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 }
}

pub struct Timestamps {
    pub pool: vk::QueryPool,
    pub count: u32,
}

impl Timestamps {
    pub fn new(gpu: &Gpu, count: u32) -> Result<Timestamps> {
        let pool = unsafe { gpu.device.create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(count), None)? };
        Ok(Timestamps { pool, count })
    }
    pub fn reset(&self, gpu: &Gpu, cb: vk::CommandBuffer) {
        unsafe { gpu.device.cmd_reset_query_pool(cb, self.pool, 0, self.count) }
    }
    /// Writes timestamp `i` after all previous work completed. On driver 621.24 a bare
    /// BOTTOM_OF_PIPE timestamp does NOT wait for a preceding dispatch (measured: ~1 us for a 1.3 ms
    /// kernel); an ALL_COMMANDS execution barrier in front of it makes it exact.
    pub fn write(&self, gpu: &Gpu, cb: vk::CommandBuffer, i: u32) {
        unsafe {
            let mb = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::MEMORY_WRITE).dst_access_mask(vk::AccessFlags::MEMORY_READ)];
            gpu.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
            gpu.device.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, i)
        }
    }
    /// Reads `n` timestamps, converted to ns.
    pub fn read(&self, gpu: &Gpu, n: u32) -> Result<Vec<f64>> {
        let mut raw = vec![0u64; n as usize];
        unsafe { gpu.device.get_query_pool_results(self.pool, 0, &mut raw, vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT)? };
        let period = gpu.props.limits.timestamp_period as f64;
        Ok(raw.iter().map(|&t| t as f64 * period).collect())
    }
}
