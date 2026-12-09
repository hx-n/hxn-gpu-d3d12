//! Direct3D 12 for Haxe: a thin layer over Direct3D 12, keeping its conventions. Shaders are
//! hxnsl's HLSL, compiled to shader model 5.1 bytecode, and bound by the registers hxnsl reports
//! in `HLSL_SLOTS`. Synchronization is explicit: a program records the resource state
//! transitions its commands need, as in Direct3D 12.

#![cfg(windows)]

use std::ffi::{CString, c_void};
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use hxn_future::Future;
use windows::Win32::Foundation::{HANDLE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR};

hxn::package!("hxn.gpu.d3d12");

/// A free-threaded Direct3D 12 or DXGI object, which Microsoft documents as usable from any
/// thread. Command lists are the exception, and their methods take `&mut self`.
struct Shared<T>(T);
unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}

fn failed(what: &str, error: windows::core::Error) -> String {
    format!("{what}: {error}")
}

fn usize_of(value: i64, what: &str) -> Result<usize, String> {
    usize::try_from(value).map_err(|_| format!("{what} cannot be {value}"))
}

fn u32_of(value: i32, what: &str) -> Result<u32, String> {
    u32::try_from(value).map_err(|_| format!("{what} cannot be {value}"))
}

/// A blob's bytes.
fn blob_bytes(blob: &ID3DBlob) -> Vec<u8> {
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
            .to_vec()
    }
}

/// A texture or vertex attribute format, DXGI's values.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum Format {
    Rgba32Float = 2,
    Rgb32Float = 6,
    Rgba16Float = 10,
    Rg32Float = 16,
    Rgba8Unorm = 28,
    Rgba8UnormSrgb = 29,
    D32Float = 40,
    R32Float = 41,
    R32Uint = 42,
    R32Sint = 43,
    R8Unorm = 61,
    Bgra8Unorm = 87,
    Bgra8UnormSrgb = 91,
}

impl Format {
    fn raw(self) -> DXGI_FORMAT {
        DXGI_FORMAT(self as i32)
    }

    fn bytes_per_pixel(self) -> u32 {
        match self {
            Format::Rgba32Float => 16,
            Format::Rgb32Float => 12,
            Format::Rgba16Float | Format::Rg32Float => 8,
            Format::R8Unorm => 1,
            _ => 4,
        }
    }
}

/// Where a buffer's memory is: GPU-only, CPU-written for the GPU to read, or GPU-written for the
/// CPU to read. Direct3D 12's values.
#[hxn::data]
#[derive(Clone, Copy, PartialEq)]
pub enum Heap {
    Default = 1,
    Upload = 2,
    Readback = 3,
}

/// Resource state bits, Direct3D 12's values, or-ed together.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum State {
    Common = 0,
    VertexAndConstantBuffer = 1,
    IndexBuffer = 2,
    RenderTarget = 4,
    UnorderedAccess = 8,
    DepthWrite = 16,
    DepthRead = 32,
    NonPixelShaderResource = 64,
    PixelShaderResource = 128,
    CopyDest = 1024,
    CopySource = 2048,
    GenericRead = 2755,
}

fn state(bits: i32) -> D3D12_RESOURCE_STATES {
    D3D12_RESOURCE_STATES(bits)
}

/// `TextureDescriptor.usage` bits, Direct3D 12's resource flags.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum TextureUsage {
    RenderTarget = 1,
    DepthStencil = 2,
    UnorderedAccess = 4,
}

#[hxn::data]
pub struct TextureDescriptor {
    pub width: i32,
    pub height: i32,
    pub format: Format,
    /// `TextureUsage` bits, or-ed together.
    pub usage: i32,
}

/// A root parameter's kind: a descriptor table, or a root descriptor for a buffer.
/// Direct3D 12's values.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum ParameterKind {
    DescriptorTable = 0,
    ConstantBuffer = 2,
    ShaderResource = 3,
    UnorderedAccess = 4,
}

#[hxn::data]
#[derive(Clone, Copy)]
pub enum Visibility {
    All = 0,
    Vertex = 1,
    Pixel = 5,
}

/// What a descriptor range holds. Direct3D 12's values.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum RangeKind {
    ShaderResource = 0,
    UnorderedAccess = 1,
    ConstantBuffer = 2,
    Sampler = 3,
}

/// `count` descriptors from register `register` of `space`, `offset` descriptors into the
/// table.
#[hxn::data]
pub struct RootRange {
    pub kind: RangeKind,
    pub count: i32,
    pub register: i32,
    pub space: i32,
    pub offset: i32,
}

/// One root parameter: a root descriptor at `register` and `space` (hxnsl's `HLSL_SLOTS`), or a
/// descriptor table of `ranges`.
#[hxn::data]
pub struct RootParameter {
    pub kind: ParameterKind,
    pub register: i32,
    pub space: i32,
    pub visibility: Visibility,
    pub ranges: Vec<RootRange>,
}

/// A shader-visible descriptor heap's kind.
#[hxn::data]
#[derive(Clone, Copy, PartialEq)]
pub enum HeapKind {
    Resources = 0,
    Samplers = 1,
}

#[hxn::data]
#[derive(Clone, Copy)]
pub enum Filter {
    Nearest = 0,
    Linear = 21,
}

#[hxn::data]
#[derive(Clone, Copy)]
pub enum AddressMode {
    Wrap = 1,
    Mirror = 2,
    Clamp = 3,
}

/// Enhanced barrier sync bits, Direct3D 12's values, or-ed together.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum BarrierSync {
    None = 0,
    All = 1,
    Draw = 2,
    IndexInput = 4,
    VertexShading = 8,
    PixelShading = 16,
    DepthStencil = 32,
    RenderTarget = 64,
    ComputeShading = 128,
    Copy = 512,
}

/// Enhanced barrier access bits, Direct3D 12's values, or-ed together.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum Access {
    Common = 0,
    VertexBuffer = 1,
    ConstantBuffer = 2,
    IndexBuffer = 4,
    RenderTarget = 8,
    UnorderedAccess = 16,
    DepthStencilWrite = 32,
    DepthStencilRead = 64,
    ShaderResource = 128,
    CopyDest = 1024,
    CopySource = 2048,
    NoAccess = -2147483648,
}

/// An enhanced barrier texture layout, Direct3D 12's values.
#[hxn::data]
#[derive(Clone, Copy)]
pub enum Layout {
    Undefined = -1,
    Common = 0,
    GenericRead = 1,
    RenderTarget = 2,
    UnorderedAccess = 3,
    DepthStencilWrite = 4,
    DepthStencilRead = 5,
    ShaderResource = 6,
    CopySource = 7,
    CopyDest = 8,
}

/// Each vertex attribute has the shader's `location` (hxnsl's `INPUT_<name>`), and its HLSL
/// semantic is `LOC<location>`. With `per_instance`, its input slot advances once for each
/// instance.
#[hxn::data]
pub struct VertexAttribute {
    pub location: i32,
    pub slot: i32,
    pub format: Format,
    pub offset: i32,
    pub per_instance: bool,
}

#[hxn::data]
#[derive(Clone, Copy)]
pub enum Topology {
    PointList = 1,
    LineList = 2,
    LineStrip = 3,
    TriangleList = 4,
    TriangleStrip = 5,
}

impl Topology {
    fn kind(self) -> D3D12_PRIMITIVE_TOPOLOGY_TYPE {
        match self {
            Topology::PointList => D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT,
            Topology::LineList | Topology::LineStrip => D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE,
            _ => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        }
    }
}

/// `Blend` sets how a pipeline blends what it draws into its target. The factors are hxn-gpu's
/// shared codes, from 0 `Zero` to 10 `SrcAlphaSaturated`, and the operations are the codes from 0
/// `Add` to 4 `Max`. When `enabled` is false, the pipeline writes its color as it is.
#[hxn::data]
pub struct Blend {
    pub enabled: bool,
    pub color_operation: i32,
    pub color_source: i32,
    pub color_destination: i32,
    pub alpha_operation: i32,
    pub alpha_source: i32,
    pub alpha_destination: i32,
}

/// Each color target of a graphics pipeline has a format, and blends as the fields after
/// `format` set, with the same codes as `Blend`.
#[hxn::data]
#[derive(Clone)]
pub struct ColorTarget {
    pub format: Format,
    pub enabled: bool,
    pub color_operation: i32,
    pub color_source: i32,
    pub color_destination: i32,
    pub alpha_operation: i32,
    pub alpha_source: i32,
    pub alpha_destination: i32,
}

// Maps each shared factor code to its D3D12 factor, in the order of hxn-gpu's `BlendFactor`.
// Direct3D takes no color factor for the alpha, so for the alpha each color factor becomes
// the matching alpha factor, as WebGPU defines it.
fn blend_factor(code: i32, alpha: bool, what: &str) -> Result<D3D12_BLEND, String> {
    Ok(match (code, alpha) {
        (0, _) => D3D12_BLEND_ZERO,
        (1, _) => D3D12_BLEND_ONE,
        (2, false) => D3D12_BLEND_SRC_COLOR,
        (3, false) => D3D12_BLEND_INV_SRC_COLOR,
        (2, true) | (4, _) => D3D12_BLEND_SRC_ALPHA,
        (3, true) | (5, _) => D3D12_BLEND_INV_SRC_ALPHA,
        (6, false) => D3D12_BLEND_DEST_COLOR,
        (7, false) => D3D12_BLEND_INV_DEST_COLOR,
        (6, true) | (8, _) => D3D12_BLEND_DEST_ALPHA,
        (7, true) | (9, _) => D3D12_BLEND_INV_DEST_ALPHA,
        (10, _) => D3D12_BLEND_SRC_ALPHA_SAT,
        _ => return Err(format!("{what} is {code}, and a blend factor is 0 to 10")),
    })
}

fn blend_operation(code: i32, what: &str) -> Result<D3D12_BLEND_OP, String> {
    Ok(match code {
        0 => D3D12_BLEND_OP_ADD,
        1 => D3D12_BLEND_OP_SUBTRACT,
        2 => D3D12_BLEND_OP_REV_SUBTRACT,
        3 => D3D12_BLEND_OP_MIN,
        4 => D3D12_BLEND_OP_MAX,
        _ => return Err(format!("{what} is {code}, and a blend operation is 0 to 4")),
    })
}

/// The DXGI factory: the adapters, WARP included.
#[hxn::interface]
pub struct Factory {
    factory: Shared<IDXGIFactory4>,
    adapters: Vec<Shared<IDXGIAdapter1>>,
}

#[hxn::methods]
impl Factory {
    pub fn create() -> Result<Factory, String> {
        hxn::log::debug!(target: "hxn.gpu.d3d12", "opening a Direct3D 12 factory");
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
            .map_err(|e| failed("creating the DXGI factory", e))?;
        let mut adapters = Vec::new();
        let mut index = 0;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
            adapters.push(Shared(adapter));
            index += 1;
        }
        Ok(Factory {
            factory: Shared(factory),
            adapters,
        })
    }

    /// The name of each adapter, in the order `createDevice` takes them.
    pub fn adapter_names(&self) -> Vec<String> {
        self.adapters
            .iter()
            .map(|a| {
                unsafe { a.0.GetDesc1() }
                    .map(|d| {
                        let end = d.Description.iter().position(|&c| c == 0).unwrap_or(128);
                        String::from_utf16_lossy(&d.Description[..end])
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Whether adapter `index` is a software one, such as WARP.
    pub fn is_software(&self, index: i32) -> bool {
        usize::try_from(index)
            .ok()
            .and_then(|i| self.adapters.get(i))
            .and_then(|a| unsafe { a.0.GetDesc1() }.ok())
            .is_some_and(|d| d.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0)
    }

    /// A flip-model swap chain of `count` buffers on the window `window` (an `HWND`, which
    /// hxn-window's `raw(0)` gives on Win32), presented by `device`'s queue.
    pub fn create_swapchain(
        &self,
        device: &Device,
        window: i64,
        width: i32,
        height: i32,
        format: Format,
        count: i32,
    ) -> Result<Swapchain, String> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: u32_of(width, "a width")?,
            Height: u32_of(height, "a height")?,
            Format: format.raw(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: u32_of(count, "a buffer count")?,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let hwnd = HWND(window as usize as *mut c_void);
        let chain: IDXGISwapChain1 = unsafe {
            self.factory
                .0
                .CreateSwapChainForHwnd(&device.shared.queue.0, hwnd, &desc, None, None)
        }
        .map_err(|e| failed("creating the swap chain", e))?;
        let chain: IDXGISwapChain3 = chain.cast().map_err(|e| failed("the swap chain", e))?;
        let mut buffers = Vec::new();
        for i in 0..desc.BufferCount {
            let resource: ID3D12Resource =
                unsafe { chain.GetBuffer(i) }.map_err(|e| failed("a swap chain buffer", e))?;
            buffers.push(Shared(resource));
        }
        Ok(Swapchain {
            chain: Shared(chain),
            buffers,
            device: device.shared.clone(),
            format,
        })
    }

    /// A device on adapter `index`, at feature level 11.0, with one direct queue.
    pub fn create_device(&self, index: i32) -> Result<Device, String> {
        let adapter = usize::try_from(index)
            .ok()
            .and_then(|i| self.adapters.get(i))
            .ok_or_else(|| format!("there is no adapter {index}"))?;
        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter.0, D3D_FEATURE_LEVEL_11_0, &mut device) }
            .map_err(|e| failed("creating the device", e))?;
        let device = device.ok_or("Direct3D 12 made no device")?;
        let queue: ID3D12CommandQueue = unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }
        .map_err(|e| failed("creating the queue", e))?;
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| failed("creating the fence", e))?;
        let _ = &self.factory;
        Ok(Device {
            shared: Arc::new(DeviceShared {
                device: Shared(device),
                queue: Shared(queue),
                fence: Shared(fence),
                signalled: Mutex::new(0),
                waiter: OnceLock::new(),
            }),
        })
    }
}

struct DeviceShared {
    device: Shared<ID3D12Device>,
    queue: Shared<ID3D12CommandQueue>,
    fence: Shared<ID3D12Fence>,
    // The last fence value signalled; submits take the next one under this lock.
    signalled: Mutex<u64>,
    // Sends `Device.execute`'s work to the thread that waits for it, started by the first.
    waiter: OnceLock<mpsc::Sender<Executed>>,
}

// Work from `Device.execute`: the fence value it signals, the command list it keeps alive, and
// the future that settles when the fence reaches that value.
struct Executed {
    shared: Arc<DeviceShared>,
    value: u64,
    recorded: Arc<Recorded>,
    completer: hxn_future::Completer<()>,
}

impl Executed {
    fn wait(self) {
        let waited = wait(&self.shared, self.value);
        drop(self.recorded);
        match waited {
            Ok(()) => self.completer.resolve(()),
            Err(e) => self.completer.reject(e),
        };
    }
}

impl DeviceShared {
    // One thread waits for every execute's fence value, in submission order, which is the order
    // the queue reaches them in. A thread for each execute would make the driver set up
    // per-thread state for every frame. The thread ends when the device's last object is dropped.
    fn waiter(&self) -> Result<&mpsc::Sender<Executed>, String> {
        if let Some(sender) = self.waiter.get() {
            return Ok(sender);
        }
        let (sender, receiver) = mpsc::channel::<Executed>();
        std::thread::Builder::new()
            .name("hxn-gpu-d3d12 fences".into())
            .spawn(move || receiver.into_iter().for_each(Executed::wait))
            .map_err(|e| format!("starting the thread that waits for the GPU: {e}"))?;
        Ok(self.waiter.get_or_init(|| sender))
    }
}

/// A device and its direct queue; every other object comes from one.
#[hxn::interface]
pub struct Device {
    shared: Arc<DeviceShared>,
}

#[hxn::methods]
impl Device {
    /// A buffer of `size` bytes in `heap`, in the state each heap requires (generic read for
    /// upload, copy destination for readback, `initial` for default), allowing unordered
    /// access when `unordered` is true.
    pub fn create_buffer(
        &self,
        size: i64,
        heap: Heap,
        initial: i32,
        unordered: bool,
    ) -> Result<Buffer, String> {
        let size = usize_of(size, "a buffer's size")?.max(1) as u64;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if unordered {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let start = match heap {
            Heap::Upload => D3D12_RESOURCE_STATE_GENERIC_READ,
            Heap::Readback => D3D12_RESOURCE_STATE_COPY_DEST,
            Heap::Default => state(initial),
        };
        let resource = self.commit(heap, &desc, start, None)?;
        Ok(Buffer {
            resource: Shared(resource),
            size: size as usize,
            heap,
        })
    }

    /// An upload buffer holding a copy of `bytes`.
    pub fn create_buffer_with(&self, bytes: &[u8]) -> Result<Buffer, String> {
        let buffer = self.create_buffer(bytes.len() as i64, Heap::Upload, 0, false)?;
        buffer.write(0, bytes)?;
        Ok(buffer)
    }

    /// A 2D texture in the default heap, in the common state, with a render target view when
    /// its usage includes `TextureUsage.RenderTarget`.
    pub fn create_texture(&self, descriptor: TextureDescriptor) -> Result<Texture, String> {
        let width = u32_of(descriptor.width, "a texture's width")?;
        let height = u32_of(descriptor.height, "a texture's height")?;
        let flags = D3D12_RESOURCE_FLAGS(descriptor.usage);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width as u64,
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: descriptor.format.raw(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
            ..Default::default()
        };
        let resource = self.commit(Heap::Default, &desc, D3D12_RESOURCE_STATE_COMMON, None)?;
        let mut made = texture(
            &self.shared.device.0,
            resource,
            descriptor.format,
            flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
        )?;
        if flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
            let d = &self.shared.device.0;
            let heap: ID3D12DescriptorHeap = unsafe {
                d.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
            }
            .map_err(|e| failed("creating the depth stencil heap", e))?;
            let handle = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
            unsafe { d.CreateDepthStencilView(&made.resource.0, None, handle) };
            made.depth = Some(Shared(heap));
        }
        Ok(made)
    }

    /// HLSL `source` compiled to shader model 5.1 bytecode for `entry` and `profile` (`cs_5_1`,
    /// `vs_5_1`, `ps_5_1`), with the compiler that ships with Windows.
    pub fn compile(&self, source: &str, entry: &str, profile: &str) -> Result<Vec<u8>, String> {
        let entry = CString::new(entry).map_err(|_| "the entry point contains a NUL")?;
        let profile = CString::new(profile).map_err(|_| "the profile contains a NUL")?;
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let compiled = unsafe {
            D3DCompile(
                source.as_ptr() as *const c_void,
                source.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(entry.as_ptr() as *const u8),
                PCSTR(profile.as_ptr() as *const u8),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(e) = compiled {
            let log = errors
                .map(|b| String::from_utf8_lossy(&blob_bytes(&b)).into_owned())
                .unwrap_or_default();
            return Err(format!("compiling the HLSL: {e}: {log}"));
        }
        Ok(blob_bytes(&code.ok_or("the compiler made no bytecode")?))
    }

    /// A root signature of root descriptors, in parameter order.
    pub fn create_root_signature(
        &self,
        parameters: Vec<RootParameter>,
    ) -> Result<RootSignature, String> {
        // Each table's ranges, kept alive until the root signature is serialized.
        let tables = parameters
            .iter()
            .map(|p| {
                p.ranges
                    .iter()
                    .map(|r| {
                        Ok(D3D12_DESCRIPTOR_RANGE {
                            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE(r.kind as i32),
                            NumDescriptors: u32_of(r.count, "a range's count")?,
                            BaseShaderRegister: u32_of(r.register, "a register")?,
                            RegisterSpace: u32_of(r.space, "a register space")?,
                            OffsetInDescriptorsFromTableStart: u32_of(r.offset, "an offset")?,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .collect::<Result<Vec<_>, String>>()?;
        let raw = parameters
            .iter()
            .zip(&tables)
            .map(|(p, ranges)| {
                let anonymous = match p.kind {
                    ParameterKind::DescriptorTable => D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: ranges.len() as u32,
                            pDescriptorRanges: ranges.as_ptr(),
                        },
                    },
                    _ => D3D12_ROOT_PARAMETER_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR {
                            ShaderRegister: u32_of(p.register, "a register")?,
                            RegisterSpace: u32_of(p.space, "a register space")?,
                        },
                    },
                };
                Ok(D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE(p.kind as i32),
                    Anonymous: anonymous,
                    ShaderVisibility: D3D12_SHADER_VISIBILITY(p.visibility as i32),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: raw.len() as u32,
            pParameters: raw.as_ptr(),
            NumStaticSamplers: 0,
            pStaticSamplers: std::ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
        };
        let mut blob: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        if let Err(e) = unsafe {
            D3D12SerializeRootSignature(
                &desc,
                D3D_ROOT_SIGNATURE_VERSION_1,
                &mut blob,
                Some(&mut errors),
            )
        } {
            let log = errors
                .map(|b| String::from_utf8_lossy(&blob_bytes(&b)).into_owned())
                .unwrap_or_default();
            return Err(format!("serializing the root signature: {e}: {log}"));
        }
        let bytes = blob_bytes(&blob.ok_or("no root signature")?);
        let signature: ID3D12RootSignature =
            unsafe { self.shared.device.0.CreateRootSignature(0, &bytes) }
                .map_err(|e| failed("creating the root signature", e))?;
        Ok(RootSignature {
            signature: Shared(signature),
        })
    }

    /// A compute pipeline state from compute shader bytecode.
    pub fn create_compute_pipeline(
        &self,
        bytecode: &[u8],
        signature: &RootSignature,
    ) -> Result<PipelineState, String> {
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&signature.signature.0) },
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytecode.as_ptr() as *const c_void,
                BytecodeLength: bytecode.len(),
            },
            ..Default::default()
        };
        let state: ID3D12PipelineState =
            unsafe { self.shared.device.0.CreateComputePipelineState(&desc) }
                .map_err(|e| failed("creating the compute pipeline state", e))?;
        Ok(PipelineState {
            state: Shared(state),
        })
    }

    /// Creates a graphics pipeline state that renders into one target of `format`, blends as
    /// `blend` describes, and has no culling and no depth.
    #[allow(clippy::too_many_arguments)]
    pub fn create_graphics_pipeline(
        &self,
        vertex: &[u8],
        pixel: &[u8],
        signature: &RootSignature,
        format: Format,
        topology: Topology,
        attributes: Vec<VertexAttribute>,
        blend: Blend,
    ) -> Result<PipelineState, String> {
        let target = ColorTarget {
            format,
            enabled: blend.enabled,
            color_operation: blend.color_operation,
            color_source: blend.color_source,
            color_destination: blend.color_destination,
            alpha_operation: blend.alpha_operation,
            alpha_source: blend.alpha_source,
            alpha_destination: blend.alpha_destination,
        };
        self.create_graphics_pipeline_with(
            vertex,
            pixel,
            signature,
            vec![target],
            false,
            Format::D32Float,
            1,
            true,
            topology,
            attributes,
        )
    }

    /// Creates a graphics pipeline state that renders into the targets of `targets`, in the
    /// order of the pixel shader's outputs, with no culling. With `has_depth`, it tests depth in
    /// a target of `depth`: the test passes when `compare` holds between a pixel's depth and the
    /// target's, with the codes from 0 `Never` to 7 `Always` that hxn-gpu's drivers share, and
    /// with `write` a pixel that passes writes its depth.
    #[allow(clippy::too_many_arguments)]
    pub fn create_graphics_pipeline_with(
        &self,
        vertex: &[u8],
        pixel: &[u8],
        signature: &RootSignature,
        targets: Vec<ColorTarget>,
        has_depth: bool,
        depth: Format,
        compare: i32,
        write: bool,
        topology: Topology,
        attributes: Vec<VertexAttribute>,
    ) -> Result<PipelineState, String> {
        if targets.is_empty() || targets.len() > 8 {
            return Err(format!(
                "a pipeline has 1 to 8 targets, not {}",
                targets.len()
            ));
        }
        if !(0..=7).contains(&compare) {
            return Err(format!("a compare function is 0 to 7, not {compare}"));
        }
        // naga names every vertex input's semantic LOC, indexed by its location.
        static SEMANTIC: &[u8] = b"LOC\0";
        let elements = attributes
            .iter()
            .map(|a| {
                Ok(D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(SEMANTIC.as_ptr()),
                    SemanticIndex: u32_of(a.location, "a location")?,
                    Format: a.format.raw(),
                    InputSlot: u32_of(a.slot, "an input slot")?,
                    AlignedByteOffset: u32_of(a.offset, "an offset")?,
                    InputSlotClass: if a.per_instance {
                        D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA
                    } else {
                        D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA
                    },
                    InstanceDataStepRate: u32::from(a.per_instance),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut state = D3D12_BLEND_DESC {
            IndependentBlendEnable: (targets.len() > 1).into(),
            ..Default::default()
        };
        let mut formats = [DXGI_FORMAT_UNKNOWN; 8];
        for (index, t) in targets.iter().enumerate() {
            formats[index] = t.format.raw();
            let target = &mut state.RenderTarget[index];
            target.RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            if t.enabled {
                target.BlendEnable = true.into();
                target.BlendOp = blend_operation(t.color_operation, "the color operation")?;
                target.SrcBlend = blend_factor(t.color_source, false, "the color source")?;
                target.DestBlend =
                    blend_factor(t.color_destination, false, "the color destination")?;
                target.BlendOpAlpha = blend_operation(t.alpha_operation, "the alpha operation")?;
                target.SrcBlendAlpha = blend_factor(t.alpha_source, true, "the alpha source")?;
                target.DestBlendAlpha =
                    blend_factor(t.alpha_destination, true, "the alpha destination")?;
            }
        }
        // Direct3D numbers comparisons from 1 `Never`.
        let depth_state = D3D12_DEPTH_STENCIL_DESC {
            DepthEnable: has_depth.into(),
            DepthWriteMask: if has_depth && write {
                D3D12_DEPTH_WRITE_MASK_ALL
            } else {
                D3D12_DEPTH_WRITE_MASK_ZERO
            },
            DepthFunc: D3D12_COMPARISON_FUNC(compare + 1),
            ..Default::default()
        };
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&signature.signature.0) },
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vertex.as_ptr() as *const c_void,
                BytecodeLength: vertex.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: pixel.as_ptr() as *const c_void,
                BytecodeLength: pixel.len(),
            },
            BlendState: state,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: elements.as_ptr(),
                NumElements: elements.len() as u32,
            },
            PrimitiveTopologyType: topology.kind(),
            NumRenderTargets: targets.len() as u32,
            RTVFormats: formats,
            DepthStencilState: depth_state,
            DSVFormat: if has_depth {
                depth.raw()
            } else {
                DXGI_FORMAT_UNKNOWN
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let state: ID3D12PipelineState =
            unsafe { self.shared.device.0.CreateGraphicsPipelineState(&desc) }
                .map_err(|e| failed("creating the graphics pipeline state", e))?;
        Ok(PipelineState {
            state: Shared(state),
        })
    }

    /// A shader-visible descriptor heap of `count` descriptors: texture views, or samplers.
    pub fn create_descriptor_heap(
        &self,
        kind: HeapKind,
        count: i32,
    ) -> Result<DescriptorHeap, String> {
        let ty = match kind {
            HeapKind::Resources => D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            HeapKind::Samplers => D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
        };
        let count = u32_of(count, "a descriptor count")?;
        let d = &self.shared.device.0;
        let heap: ID3D12DescriptorHeap = unsafe {
            d.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: ty,
                NumDescriptors: count,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .map_err(|e| failed("creating the descriptor heap", e))?;
        let increment = unsafe { d.GetDescriptorHandleIncrementSize(ty) } as usize;
        Ok(DescriptorHeap {
            shared: self.shared.clone(),
            heap: Shared(heap),
            kind,
            count: count as usize,
            increment,
        })
    }

    /// Whether the device takes enhanced barriers (`CommandList.bufferBarrier`,
    /// `textureBarrier`).
    pub fn supports_enhanced_barriers(&self) -> bool {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        let asked = unsafe {
            self.shared.device.0.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                &mut options as *mut _ as *mut c_void,
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        asked.is_ok() && options.EnhancedBarriersSupported.as_bool()
    }

    /// A direct command list and its allocator, open for recording.
    pub fn create_command_list(&self) -> Result<CommandList, String> {
        let d = &self.shared.device.0;
        let allocator: ID3D12CommandAllocator =
            unsafe { d.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
                .map_err(|e| failed("creating the command allocator", e))?;
        let list: ID3D12GraphicsCommandList =
            unsafe { d.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None) }
                .map_err(|e| failed("creating the command list", e))?;
        Ok(CommandList {
            recorded: Arc::new(Recorded {
                list: Shared(list),
                _allocator: Shared(allocator),
            }),
            closed: false,
        })
    }

    /// Closes and executes `commands`, and waits for the GPU to finish them.
    #[hxn(blocking)]
    pub fn execute_and_wait(&self, commands: &mut CommandList) -> Result<(), String> {
        let (value, _) = self.execute_fenced(commands)?;
        wait(&self.shared, value)
    }

    /// Closes and executes `commands`. The future settles when the GPU has finished them.
    pub fn execute(&self, commands: &mut CommandList) -> Result<Future<()>, String> {
        let waiter = self.shared.waiter()?;
        let (value, recorded) = self.execute_fenced(commands)?;
        let (completer, future) = hxn_future::pending();
        // The command list and allocator stay alive until the fence reaches `value`.
        let executed = Executed {
            shared: self.shared.clone(),
            value,
            recorded,
            completer,
        };
        if let Err(mpsc::SendError(executed)) = waiter.send(executed) {
            executed.wait();
        }
        Ok(future)
    }
}

/// A texture over `resource`, with a render target view when `target` is true.
fn texture(
    d: &ID3D12Device,
    resource: ID3D12Resource,
    format: Format,
    target: bool,
) -> Result<Texture, String> {
    let desc = unsafe { resource.GetDesc() };
    let rtv = if target {
        let heap: ID3D12DescriptorHeap = unsafe {
            d.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
        }
        .map_err(|e| failed("creating the render target heap", e))?;
        let handle = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        unsafe { d.CreateRenderTargetView(&resource, None, handle) };
        Some(Shared(heap))
    } else {
        None
    };
    Ok(Texture {
        resource: Shared(resource),
        target: rtv,
        depth: None,
        width: desc.Width as u32,
        height: desc.Height,
        format,
    })
}

/// Blocks until the device's fence reaches `value`: a null event makes the call wait.
fn wait(shared: &DeviceShared, value: u64) -> Result<(), String> {
    unsafe {
        shared
            .fence
            .0
            .SetEventOnCompletion(value, HANDLE::default())
    }
    .map_err(|e| failed("waiting for the GPU", e))
}

impl Device {
    fn commit(
        &self,
        heap: Heap,
        desc: &D3D12_RESOURCE_DESC,
        start: D3D12_RESOURCE_STATES,
        clear: Option<&D3D12_CLEAR_VALUE>,
    ) -> Result<ID3D12Resource, String> {
        let properties = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE(heap as i32),
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            self.shared.device.0.CreateCommittedResource(
                &properties,
                D3D12_HEAP_FLAG_NONE,
                desc,
                start,
                clear.map(|c| c as *const _),
                &mut resource,
            )
        }
        .map_err(|e| failed("creating the resource", e))?;
        resource.ok_or_else(|| "Direct3D 12 made no resource".into())
    }

    fn execute_fenced(&self, commands: &mut CommandList) -> Result<(u64, Arc<Recorded>), String> {
        commands.close_recording()?;
        let list: ID3D12CommandList = commands
            .recorded
            .list
            .0
            .cast()
            .map_err(|e| failed("the command list", e))?;
        let mut signalled = self
            .shared
            .signalled
            .lock()
            .map_err(|_| "the fence's lock is poisoned")?;
        unsafe { self.shared.queue.0.ExecuteCommandLists(&[Some(list)]) };
        let value = *signalled + 1;
        unsafe { self.shared.queue.0.Signal(&self.shared.fence.0, value) }
            .map_err(|e| failed("signalling the fence", e))?;
        *signalled = value;
        Ok((value, commands.recorded.clone()))
    }
}

/// A buffer. An upload or readback buffer can be written or read by the CPU.
#[hxn::interface]
pub struct Buffer {
    resource: Shared<ID3D12Resource>,
    size: usize,
    heap: Heap,
}

#[hxn::methods]
impl Buffer {
    pub fn size(&self) -> i64 {
        self.size as i64
    }

    /// Copies `bytes` into an upload buffer at `offset`.
    pub fn write(&self, offset: i64, bytes: &[u8]) -> Result<(), String> {
        if self.heap != Heap::Upload {
            return Err("only an upload buffer can be written".into());
        }
        let start = self.range(offset, bytes.len())?;
        let base = self.map()?;
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(start), bytes.len());
            self.resource.0.Unmap(0, None);
        }
        Ok(())
    }

    /// `length` bytes of a readback buffer from `offset`.
    pub fn read(&self, offset: i64, length: i64) -> Result<Vec<u8>, String> {
        if self.heap != Heap::Readback {
            return Err("only a readback buffer can be read".into());
        }
        let length = usize_of(length, "a length")?;
        let start = self.range(offset, length)?;
        let base = self.map()?;
        let bytes = unsafe { std::slice::from_raw_parts(base.add(start), length) }.to_vec();
        unsafe {
            self.resource
                .0
                .Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }))
        };
        Ok(bytes)
    }
}

impl Buffer {
    fn range(&self, offset: i64, length: usize) -> Result<usize, String> {
        let start = usize_of(offset, "an offset")?;
        if start.checked_add(length).is_none_or(|end| end > self.size) {
            return Err(format!(
                "{length} bytes at {start} run past the buffer's {}",
                self.size
            ));
        }
        Ok(start)
    }

    fn map(&self) -> Result<*mut u8, String> {
        let mut data: *mut c_void = std::ptr::null_mut();
        unsafe { self.resource.0.Map(0, None, Some(&mut data)) }
            .map_err(|e| failed("mapping the buffer", e))?;
        Ok(data as *mut u8)
    }
}

/// `RenderTargets` collects the attachments of a pass: render targets in order, and an optional
/// depth target. `CommandList.setRenderTargets` renders into them.
#[hxn::interface]
pub struct RenderTargets {
    colors: Vec<(D3D12_CPU_DESCRIPTOR_HANDLE, Option<[f32; 4]>)>,
    depth: Option<(D3D12_CPU_DESCRIPTOR_HANDLE, Option<f32>)>,
    width: u32,
    height: u32,
}

#[hxn::methods]
impl RenderTargets {
    pub fn create() -> RenderTargets {
        RenderTargets {
            colors: Vec::new(),
            depth: None,
            width: 0,
            height: 0,
        }
    }

    /// Adds the next render target, `target`, cleared first to `red`, `green`, `blue`, `alpha`,
    /// or with `keep` drawn over as it is.
    #[allow(clippy::too_many_arguments)]
    pub fn color(
        &mut self,
        target: &Texture,
        keep: bool,
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    ) -> Result<(), String> {
        let heap = target
            .target
            .as_ref()
            .ok_or("the texture is not a render target")?;
        if self.colors.is_empty() {
            self.width = target.width;
            self.height = target.height;
        }
        let handle = unsafe { heap.0.GetCPUDescriptorHandleForHeapStart() };
        let clear = (!keep).then_some([red as f32, green as f32, blue as f32, alpha as f32]);
        self.colors.push((handle, clear));
        Ok(())
    }

    /// Sets the depth target, `target`, cleared first to `clear`, or with `keep` tested against
    /// as it is.
    pub fn depth(&mut self, target: &Texture, keep: bool, clear: f64) -> Result<(), String> {
        let heap = target
            .depth
            .as_ref()
            .ok_or("the texture is not a depth target")?;
        let handle = unsafe { heap.0.GetCPUDescriptorHandleForHeapStart() };
        self.depth = Some((handle, (!keep).then_some(clear as f32)));
        Ok(())
    }
}

/// A 2D texture in the default heap.
#[hxn::interface]
pub struct Texture {
    resource: Shared<ID3D12Resource>,
    target: Option<Shared<ID3D12DescriptorHeap>>,
    // The depth stencil view of a depth texture.
    depth: Option<Shared<ID3D12DescriptorHeap>>,
    width: u32,
    height: u32,
    format: Format,
}

#[hxn::methods]
impl Texture {
    pub fn width(&self) -> i32 {
        self.width as i32
    }

    pub fn height(&self) -> i32 {
        self.height as i32
    }

    /// The bytes between rows when `CommandList.copyTextureToBuffer` copies it: its row,
    /// rounded up to Direct3D 12's 256-byte alignment.
    pub fn copy_pitch(&self) -> i32 {
        self.pitch() as i32
    }
}

impl Texture {
    fn pitch(&self) -> u32 {
        let row = self.width * self.format.bytes_per_pixel();
        row.div_ceil(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT) * D3D12_TEXTURE_DATA_PITCH_ALIGNMENT
    }
}

/// A shader-visible descriptor heap, written descriptor by descriptor.
#[hxn::interface]
pub struct DescriptorHeap {
    shared: Arc<DeviceShared>,
    heap: Shared<ID3D12DescriptorHeap>,
    kind: HeapKind,
    count: usize,
    increment: usize,
}

#[hxn::methods]
impl DescriptorHeap {
    /// Writes a shader resource view of all of `texture` at descriptor `index`.
    pub fn write_texture(&mut self, index: i32, texture: &Texture) -> Result<(), String> {
        let handle = self.cpu(index, HeapKind::Resources)?;
        let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: texture.format.raw(),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        unsafe {
            self.shared
                .device
                .0
                .CreateShaderResourceView(&texture.resource.0, Some(&view), handle)
        };
        Ok(())
    }

    /// Writes a sampler at descriptor `index`.
    pub fn write_sampler(
        &mut self,
        index: i32,
        filter: Filter,
        address: AddressMode,
    ) -> Result<(), String> {
        let handle = self.cpu(index, HeapKind::Samplers)?;
        let address = D3D12_TEXTURE_ADDRESS_MODE(address as i32);
        let desc = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER(filter as i32),
            AddressU: address,
            AddressV: address,
            AddressW: address,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        unsafe { self.shared.device.0.CreateSampler(&desc, handle) };
        Ok(())
    }
}

impl DescriptorHeap {
    fn cpu(&self, index: i32, kind: HeapKind) -> Result<D3D12_CPU_DESCRIPTOR_HANDLE, String> {
        if self.kind != kind {
            return Err("the descriptor does not belong in this kind of heap".into());
        }
        let at = self.at(index)?;
        let start = unsafe { self.heap.0.GetCPUDescriptorHandleForHeapStart() };
        Ok(D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: start.ptr + at * self.increment,
        })
    }

    fn gpu(&self, index: i32) -> Result<D3D12_GPU_DESCRIPTOR_HANDLE, String> {
        let at = self.at(index)?;
        let start = unsafe { self.heap.0.GetGPUDescriptorHandleForHeapStart() };
        Ok(D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: start.ptr + (at * self.increment) as u64,
        })
    }

    fn at(&self, index: i32) -> Result<usize, String> {
        usize::try_from(index)
            .ok()
            .filter(|&i| i < self.count)
            .ok_or_else(|| format!("the heap has no descriptor {index}"))
    }
}

/// A swap chain on a window: its buffers are render targets, presented in turn.
#[hxn::interface]
pub struct Swapchain {
    chain: Shared<IDXGISwapChain3>,
    buffers: Vec<Shared<ID3D12Resource>>,
    device: Arc<DeviceShared>,
    format: Format,
}

#[hxn::methods]
impl Swapchain {
    /// The buffer to render into next.
    pub fn current_index(&self) -> i32 {
        unsafe { self.chain.0.GetCurrentBackBufferIndex() as i32 }
    }

    /// Buffer `index` as a render target texture. It is in the common (present) state.
    pub fn buffer(&self, index: i32) -> Result<Texture, String> {
        let resource = usize::try_from(index)
            .ok()
            .and_then(|i| self.buffers.get(i))
            .ok_or_else(|| format!("the swap chain has no buffer {index}"))?;
        texture(&self.device.device.0, resource.0.clone(), self.format, true)
    }

    /// Presents the current buffer, after `interval` vertical blanks (0 presents at once).
    pub fn present(&self, interval: i32) -> Result<(), String> {
        unsafe {
            self.chain
                .0
                .Present(u32_of(interval, "an interval")?, DXGI_PRESENT(0))
        }
        .ok()
        .map_err(|e| failed("presenting", e))
    }
}

#[hxn::interface]
pub struct RootSignature {
    signature: Shared<ID3D12RootSignature>,
}

#[hxn::methods]
impl RootSignature {}

#[hxn::interface]
pub struct PipelineState {
    state: Shared<ID3D12PipelineState>,
}

#[hxn::methods]
impl PipelineState {}

/// A command list and its allocator, kept until the GPU has finished them.
struct Recorded {
    list: Shared<ID3D12GraphicsCommandList>,
    _allocator: Shared<ID3D12CommandAllocator>,
}

/// Records commands until a `Device.execute`. Not thread-safe: its methods take `&mut self`.
#[hxn::interface]
pub struct CommandList {
    recorded: Arc<Recorded>,
    closed: bool,
}

#[hxn::methods]
impl CommandList {
    pub fn set_compute_root_signature(&mut self, signature: &RootSignature) -> Result<(), String> {
        let list = self.recording()?;
        unsafe { list.SetComputeRootSignature(&signature.signature.0) };
        Ok(())
    }

    pub fn set_graphics_root_signature(&mut self, signature: &RootSignature) -> Result<(), String> {
        let list = self.recording()?;
        unsafe { list.SetGraphicsRootSignature(&signature.signature.0) };
        Ok(())
    }

    pub fn set_pipeline_state(&mut self, state: &PipelineState) -> Result<(), String> {
        let list = self.recording()?;
        unsafe { list.SetPipelineState(&state.state.0) };
        Ok(())
    }

    /// Binds `buffer` to root parameter `index` of the compute root signature, as the kind of
    /// descriptor that parameter is.
    pub fn set_compute_root_buffer(
        &mut self,
        index: i32,
        kind: ParameterKind,
        buffer: &Buffer,
    ) -> Result<(), String> {
        if matches!(kind, ParameterKind::DescriptorTable) {
            return Err("a descriptor table binds with a set_*_root_table call".into());
        }
        let list = self.recording()?;
        let (index, address) = (u32_of(index, "a root parameter")?, unsafe {
            buffer.resource.0.GetGPUVirtualAddress()
        });
        unsafe {
            match kind {
                ParameterKind::ConstantBuffer => {
                    list.SetComputeRootConstantBufferView(index, address)
                }
                ParameterKind::ShaderResource => {
                    list.SetComputeRootShaderResourceView(index, address)
                }
                ParameterKind::UnorderedAccess => {
                    list.SetComputeRootUnorderedAccessView(index, address)
                }
                ParameterKind::DescriptorTable => {}
            }
        };
        Ok(())
    }

    /// Binds `buffer` to root parameter `index` of the graphics root signature.
    pub fn set_graphics_root_buffer(
        &mut self,
        index: i32,
        kind: ParameterKind,
        buffer: &Buffer,
    ) -> Result<(), String> {
        if matches!(kind, ParameterKind::DescriptorTable) {
            return Err("a descriptor table binds with a set_*_root_table call".into());
        }
        let list = self.recording()?;
        let (index, address) = (u32_of(index, "a root parameter")?, unsafe {
            buffer.resource.0.GetGPUVirtualAddress()
        });
        unsafe {
            match kind {
                ParameterKind::ConstantBuffer => {
                    list.SetGraphicsRootConstantBufferView(index, address)
                }
                ParameterKind::ShaderResource => {
                    list.SetGraphicsRootShaderResourceView(index, address)
                }
                ParameterKind::UnorderedAccess => {
                    list.SetGraphicsRootUnorderedAccessView(index, address)
                }
                ParameterKind::DescriptorTable => {}
            }
        };
        Ok(())
    }

    /// Makes `resources` and `samplers` the shader-visible heaps descriptor tables index.
    pub fn set_descriptor_heaps(
        &mut self,
        resources: &DescriptorHeap,
        samplers: &DescriptorHeap,
    ) -> Result<(), String> {
        let list = self.recording()?;
        unsafe {
            list.SetDescriptorHeaps(&[
                Some(resources.heap.0.clone()),
                Some(samplers.heap.0.clone()),
            ])
        };
        Ok(())
    }

    /// Makes `heap` the one shader-visible heap descriptor tables index.
    pub fn set_descriptor_heap(&mut self, heap: &DescriptorHeap) -> Result<(), String> {
        let list = self.recording()?;
        unsafe { list.SetDescriptorHeaps(&[Some(heap.heap.0.clone())]) };
        Ok(())
    }

    /// Binds the table at descriptor `offset` of `heap` to root parameter `index` of the compute
    /// root signature.
    pub fn set_compute_root_table(
        &mut self,
        index: i32,
        heap: &DescriptorHeap,
        offset: i32,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let (index, handle) = (u32_of(index, "a root parameter")?, heap.gpu(offset)?);
        unsafe { list.SetComputeRootDescriptorTable(index, handle) };
        Ok(())
    }

    /// Binds the table at descriptor `offset` of `heap` to root parameter `index` of the
    /// graphics root signature.
    pub fn set_graphics_root_table(
        &mut self,
        index: i32,
        heap: &DescriptorHeap,
        offset: i32,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let (index, handle) = (u32_of(index, "a root parameter")?, heap.gpu(offset)?);
        unsafe { list.SetGraphicsRootDescriptorTable(index, handle) };
        Ok(())
    }

    /// An enhanced barrier on all of `buffer`: work in `sync_before` doing `access_before`
    /// finishes, and its writes are visible, before work in `sync_after` doing `access_after`.
    pub fn buffer_barrier(
        &mut self,
        buffer: &Buffer,
        sync_before: i32,
        access_before: i32,
        sync_after: i32,
        access_after: i32,
    ) -> Result<(), String> {
        let list = self.enhanced()?;
        let barrier = D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(sync_before),
            SyncAfter: D3D12_BARRIER_SYNC(sync_after),
            AccessBefore: D3D12_BARRIER_ACCESS(access_before),
            AccessAfter: D3D12_BARRIER_ACCESS(access_after),
            pResource: unsafe { std::mem::transmute_copy(&buffer.resource.0) },
            Offset: 0,
            Size: u64::MAX,
        };
        let group = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: &barrier,
            },
        };
        unsafe { list.Barrier(&[group]) };
        Ok(())
    }

    /// An enhanced barrier on all of `texture` that also moves it from layout `from` to `to`.
    #[allow(clippy::too_many_arguments)]
    pub fn texture_barrier(
        &mut self,
        texture: &Texture,
        sync_before: i32,
        access_before: i32,
        from: Layout,
        sync_after: i32,
        access_after: i32,
        to: Layout,
    ) -> Result<(), String> {
        let list = self.enhanced()?;
        let barrier = D3D12_TEXTURE_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(sync_before),
            SyncAfter: D3D12_BARRIER_SYNC(sync_after),
            AccessBefore: D3D12_BARRIER_ACCESS(access_before),
            AccessAfter: D3D12_BARRIER_ACCESS(access_after),
            LayoutBefore: D3D12_BARRIER_LAYOUT(from as i32),
            LayoutAfter: D3D12_BARRIER_LAYOUT(to as i32),
            pResource: unsafe { std::mem::transmute_copy(&texture.resource.0) },
            // An index of all ones means every subresource.
            Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                IndexOrFirstMipLevel: u32::MAX,
                NumMipLevels: 0,
                FirstArraySlice: 0,
                NumArraySlices: 0,
                FirstPlane: 0,
                NumPlanes: 0,
            },
            Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        };
        let group = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: &barrier,
            },
        };
        unsafe { list.Barrier(&[group]) };
        Ok(())
    }

    /// Copies all of `buffer`, rows `texture.copyPitch()` bytes apart, into `texture`, which
    /// must be in the copy destination state.
    pub fn copy_buffer_to_texture(
        &mut self,
        texture: &Texture,
        buffer: &Buffer,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let needed = texture.pitch() as usize * texture.height as usize;
        if buffer.size < needed {
            return Err(format!(
                "the buffer holds {} bytes and the texture needs {needed}",
                buffer.size
            ));
        }
        let destination = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&texture.resource.0) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&buffer.resource.0) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: texture.format.raw(),
                        Width: texture.width,
                        Height: texture.height,
                        Depth: 1,
                        RowPitch: texture.pitch(),
                    },
                },
            },
        };
        unsafe { list.CopyTextureRegion(&destination, 0, 0, 0, &source, None) };
        Ok(())
    }

    /// Copies `buffer` into the `width` by `height` pixels at `x`, `y` of `texture`, which must
    /// be in the copy destination state. Each row in `buffer` starts at a multiple of 256 bytes:
    /// the length of a row, `width` pixels, is rounded up to the next multiple of 256.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_buffer_to_texture_region(
        &mut self,
        texture: &Texture,
        buffer: &Buffer,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let (x, y) = (u32_of(x, "x")?, u32_of(y, "y")?);
        let (width, height) = (u32_of(width, "a width")?, u32_of(height, "a height")?);
        if x + width > texture.width || y + height > texture.height {
            return Err(format!(
                "a {width}x{height} region at {x}, {y} goes past the edge of the texture"
            ));
        }
        let pitch = (width * texture.format.bytes_per_pixel())
            .div_ceil(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT)
            * D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
        let needed = pitch as usize * height as usize;
        if buffer.size < needed {
            return Err(format!(
                "the buffer holds {} bytes and the region needs {needed}",
                buffer.size
            ));
        }
        let destination = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&texture.resource.0) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&buffer.resource.0) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: texture.format.raw(),
                        Width: width,
                        Height: height,
                        Depth: 1,
                        RowPitch: pitch,
                    },
                },
            },
        };
        unsafe { list.CopyTextureRegion(&destination, x, y, 0, &source, None) };
        Ok(())
    }

    pub fn dispatch(&mut self, x: i32, y: i32, z: i32) -> Result<(), String> {
        let list = self.recording()?;
        unsafe {
            list.Dispatch(
                u32_of(x, "a group count")?,
                u32_of(y, "a group count")?,
                u32_of(z, "a group count")?,
            )
        };
        Ok(())
    }

    /// Moves `buffer` from state `before` to `after` (`State` bits).
    pub fn transition_buffer(
        &mut self,
        buffer: &Buffer,
        before: i32,
        after: i32,
    ) -> Result<(), String> {
        self.transition(&buffer.resource.0, before, after)
    }

    /// Moves `texture` from state `before` to `after` (`State` bits).
    pub fn transition_texture(
        &mut self,
        texture: &Texture,
        before: i32,
        after: i32,
    ) -> Result<(), String> {
        self.transition(&texture.resource.0, before, after)
    }

    /// Waits for unordered-access writes to `buffer` before later unordered access to it.
    pub fn uav_barrier(&mut self, buffer: &Buffer) -> Result<(), String> {
        let list = self.recording()?;
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(&buffer.resource.0) },
                }),
            },
        };
        unsafe { list.ResourceBarrier(&[barrier]) };
        Ok(())
    }

    /// Renders into the attachments of `targets`, each in its render target or depth write
    /// state, clearing the ones it asks to clear, and sets the viewport and the scissor to the
    /// whole of them.
    pub fn set_render_targets(&mut self, targets: &mut RenderTargets) -> Result<(), String> {
        let list = self.recording()?;
        if targets.colors.is_empty() {
            return Err("a pass renders into at least one target".into());
        }
        let handles: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> =
            targets.colors.iter().map(|(h, _)| *h).collect();
        let depth = targets.depth.map(|(h, _)| h);
        unsafe {
            list.OMSetRenderTargets(
                handles.len() as u32,
                Some(handles.as_ptr()),
                false,
                depth.as_ref().map(|h| h as *const _),
            );
            for (handle, clear) in &targets.colors {
                if let Some(color) = clear {
                    list.ClearRenderTargetView(*handle, color, None);
                }
            }
            if let Some((handle, Some(value))) = targets.depth {
                list.ClearDepthStencilView(handle, D3D12_CLEAR_FLAG_DEPTH, value, 0, None);
            }
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: targets.width as f32,
                Height: targets.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: targets.width as i32,
                bottom: targets.height as i32,
            }]);
        }
        Ok(())
    }

    /// Renders into `target`, which must be in the render target state. The pass clears
    /// `target` to `red`, `green`, `blue`, `alpha`, or with `keep` draws over what it holds. It
    /// also sets the viewport and the scissor to the whole target.
    pub fn set_render_target(
        &mut self,
        target: &Texture,
        keep: bool,
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let heap = target
            .target
            .as_ref()
            .ok_or("the texture is not a render target")?;
        let handle = unsafe { heap.0.GetCPUDescriptorHandleForHeapStart() };
        let color = [red as f32, green as f32, blue as f32, alpha as f32];
        unsafe {
            list.OMSetRenderTargets(1, Some(&handle), false, None);
            if !keep {
                list.ClearRenderTargetView(handle, &color, None);
            }
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target.width as f32,
                Height: target.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: target.width as i32,
                bottom: target.height as i32,
            }]);
        }
        Ok(())
    }

    pub fn set_topology(&mut self, topology: Topology) -> Result<(), String> {
        let raw = match topology {
            Topology::PointList => D3D_PRIMITIVE_TOPOLOGY_POINTLIST,
            Topology::LineList => D3D_PRIMITIVE_TOPOLOGY_LINELIST,
            Topology::LineStrip => D3D_PRIMITIVE_TOPOLOGY_LINESTRIP,
            Topology::TriangleList => D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            Topology::TriangleStrip => D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
        };
        let list = self.recording()?;
        unsafe { list.IASetPrimitiveTopology(raw) };
        Ok(())
    }

    /// Binds `buffer`, from `offset` bytes in, to input slot `slot`, with `stride` bytes for each
    /// vertex or instance.
    pub fn set_vertex_buffer(
        &mut self,
        slot: i32,
        buffer: &Buffer,
        stride: i32,
        offset: i64,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let offset = usize::try_from(offset)
            .ok()
            .filter(|o| *o < buffer.size)
            .ok_or_else(|| format!("offset {offset} is outside the buffer"))?;
        let view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: unsafe { buffer.resource.0.GetGPUVirtualAddress() } + offset as u64,
            SizeInBytes: (buffer.size - offset) as u32,
            StrideInBytes: u32_of(stride, "a stride")?,
        };
        unsafe { list.IASetVertexBuffers(u32_of(slot, "an input slot")?, Some(&[view])) };
        Ok(())
    }

    /// Maps clip space onto the `width` by `height` pixels at `x`, `y` of the target.
    pub fn set_viewport(&mut self, x: f64, y: f64, width: f64, height: f64) -> Result<(), String> {
        let list = self.recording()?;
        unsafe {
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: x as f32,
                TopLeftY: y as f32,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }])
        };
        Ok(())
    }

    /// Draws only inside the `width` by `height` pixels at `x`, `y` of the target.
    pub fn set_scissor(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<(), String> {
        let list = self.recording()?;
        unsafe {
            list.RSSetScissorRects(&[RECT {
                left: x,
                top: y,
                right: x + width,
                bottom: y + height,
            }])
        };
        Ok(())
    }

    /// Draws `count` vertices from `first`, `instances` times.
    pub fn draw(&mut self, count: i32, instances: i32, first: i32) -> Result<(), String> {
        let list = self.recording()?;
        unsafe {
            list.DrawInstanced(
                u32_of(count, "a vertex count")?,
                u32_of(instances, "an instance count")?,
                u32_of(first, "a first vertex")?,
                0,
            )
        };
        Ok(())
    }

    /// Copies all of `source` into `destination`, which must be at least as large.
    pub fn copy_buffer(&mut self, destination: &Buffer, source: &Buffer) -> Result<(), String> {
        let list = self.recording()?;
        if destination.size < source.size {
            return Err("the destination is smaller than the source".into());
        }
        unsafe {
            list.CopyBufferRegion(
                &destination.resource.0,
                0,
                &source.resource.0,
                0,
                source.size as u64,
            )
        };
        Ok(())
    }

    /// Copies all of `texture`, in the copy source state, into `buffer`, rows
    /// `texture.copyPitch()` bytes apart.
    pub fn copy_texture_to_buffer(
        &mut self,
        texture: &Texture,
        buffer: &Buffer,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let needed = texture.pitch() as usize * texture.height as usize;
        if buffer.size < needed {
            return Err(format!(
                "the buffer holds {} bytes and the copy needs {needed}",
                buffer.size
            ));
        }
        let destination = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&buffer.resource.0) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: texture.format.raw(),
                        Width: texture.width,
                        Height: texture.height,
                        Depth: 1,
                        RowPitch: texture.pitch(),
                    },
                },
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&texture.resource.0) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        unsafe { list.CopyTextureRegion(&destination, 0, 0, 0, &source, None) };
        Ok(())
    }
}

impl CommandList {
    fn recording(&self) -> Result<&ID3D12GraphicsCommandList, String> {
        if self.closed {
            return Err("the command list was executed; record into a new one".into());
        }
        Ok(&self.recorded.list.0)
    }

    /// The list as the interface that records enhanced barriers.
    fn enhanced(&self) -> Result<ID3D12GraphicsCommandList7, String> {
        self.recording()?
            .cast()
            .map_err(|e| failed("the device takes no enhanced barriers", e))
    }

    fn transition(
        &mut self,
        resource: &ID3D12Resource,
        before: i32,
        after: i32,
    ) -> Result<(), String> {
        let list = self.recording()?;
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(resource) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: state(before),
                    StateAfter: state(after),
                }),
            },
        };
        unsafe { list.ResourceBarrier(&[barrier]) };
        Ok(())
    }

    fn close_recording(&mut self) -> Result<(), String> {
        let list = self.recording()?;
        unsafe { list.Close() }.map_err(|e| failed("closing the command list", e))?;
        self.closed = true;
        Ok(())
    }
}
