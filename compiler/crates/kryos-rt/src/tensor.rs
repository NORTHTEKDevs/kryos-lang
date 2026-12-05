//! KryosTensor - N-dimensional f64 tensor with shape tracking,
//! element-wise ops, reductions, linear algebra, and ML primitives.
//!
//! Every tensor is heap-allocated. Functions are `#[no_mangle] extern "C"`
//! for linking from compiled Kryos code. Handles are `*mut KryosTensor`
//! cast to `i64`.
//!
//! # Unsafe invariants (file-wide)
//!
//! See `docs/17-unsafe-audit.md` patterns 1 (FFI handle reconstruction), 2
//! (slice::from_raw_parts), and 3 (alloc/dealloc).
//!
//! * Every entry point that takes an `i64` tensor handle checks `handle != 0`
//!   before deref, and trusts that the type checker upstream rejected calls
//!   passing a non-tensor handle.
//! * `data`, `shape`, and `strides` pointers inside `KryosTensor` are valid
//!   for `len * sizeof(f64)`, `rank * sizeof(i64)`, and `rank * sizeof(i64)`
//!   bytes respectively, allocated via `Layout` reconstructed from the same
//!   header fields at drop time.
//! * `kryos_tensor_release` is the single deallocation path; all builders
//!   produce one logical refcount.

use std::alloc::{alloc, alloc_zeroed, dealloc, Layout};
use std::ptr;

/// Heap-allocated N-dimensional tensor of f64.
#[repr(C)]
pub struct KryosTensor {
    pub data: *mut f64,
    pub shape: *mut i64,
    pub ndim: i64,
    pub numel: i64,
}

fn tensor_layout(numel: usize) -> Layout {
    Layout::from_size_align(numel * 8, 8).unwrap()
}

fn shape_layout(ndim: usize) -> Layout {
    Layout::from_size_align(ndim * 8, 8).unwrap()
}

/// Every live tensor, by address. A tensor handle is a plain `i64` in the
/// std::tensor API, so any integer can be passed where one is expected; each
/// native checks the handle is one this runtime allocated and has not freed
/// before it dereferences it (LEDGER B9: an unchecked handle read and wrote
/// arbitrary memory, and freed arbitrary addresses, with no capability).
///
/// G4-V4: the handle is a never-reused ID from [`crate::live_handles`], not
/// the tensor's address, so a freed handle cannot alias the next tensor
/// allocated at the same address.
static LIVE_TENSORS: crate::live_handles::LiveHandles = crate::live_handles::LiveHandles::new("tensor");

/// Registers a freshly built tensor and returns the handle the program sees.
fn publish(t: *mut KryosTensor) -> i64 {
    LIVE_TENSORS.insert(t as usize) as i64
}

fn tensor_panic(msg: &str) -> ! {
    crate::panic::kryos_panic(msg.as_ptr(), msg.len())
}

/// Allocate a new tensor with given shape. Data is zeroed.
///
/// Every dimension must be >= 0 and the element count must fit an
/// allocation: the ops index the data by the dimensions, so a negative
/// dimension (whose product can still be positive) or an overflowing
/// product would let them walk past the buffer.
unsafe fn alloc_tensor(shape: &[i64]) -> *mut KryosTensor {
    let ndim = shape.len();
    let mut numel: i64 = 1;
    for &d in shape {
        if d < 0 {
            tensor_panic(&format!("tensor: negative dimension {d} in shape {shape:?}"));
        }
        numel = match numel.checked_mul(d) {
            Some(n) => n,
            None => tensor_panic(&format!("tensor: shape {shape:?} has too many elements")),
        };
    }
    let numel_usize = numel as usize;
    let data_layout = match Layout::array::<f64>(numel_usize) {
        Ok(l) => l,
        Err(_) => tensor_panic(&format!("tensor: shape {shape:?} has too many elements")),
    };

    let data = if numel_usize > 0 {
        let d = alloc_zeroed(data_layout) as *mut f64;
        if d.is_null() {
            std::alloc::handle_alloc_error(data_layout);
        }
        d
    } else {
        ptr::null_mut()
    };

    // A 0-d tensor has no dimensions: a zero-size allocation is undefined
    // behaviour, so it gets a dangling (never dereferenced, never freed) one.
    let shape_ptr = if ndim > 0 {
        let sp = alloc(shape_layout(ndim)) as *mut i64;
        if sp.is_null() {
            std::alloc::handle_alloc_error(shape_layout(ndim));
        }
        ptr::copy_nonoverlapping(shape.as_ptr(), sp, ndim);
        sp
    } else {
        ptr::NonNull::<i64>::dangling().as_ptr()
    };

    let t = alloc(Layout::new::<KryosTensor>()) as *mut KryosTensor;
    if t.is_null() {
        std::alloc::handle_alloc_error(Layout::new::<KryosTensor>());
    }
    (*t).data = data;
    (*t).shape = shape_ptr;
    (*t).ndim = ndim as i64;
    (*t).numel = numel;
    t
}

fn read_shape(shape_ptr: *const i64, ndim: i64) -> Vec<i64> {
    if shape_ptr.is_null() || ndim <= 0 {
        return vec![];
    }
    unsafe { std::slice::from_raw_parts(shape_ptr, ndim as usize).to_vec() }
}

fn as_tensor(handle: i64) -> crate::live_handles::Pinned<KryosTensor> {
    LIVE_TENSORS.pin(handle as usize)
}

// ── Creation ────────────────────────────────────────────────────────

/// Create a tensor of zeros. `shape_ptr` is a pointer to an i64 array of length `ndim`.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_zeros(shape_ptr: *const i64, ndim: i64) -> i64 {
    let shape = read_shape(shape_ptr, ndim);
    publish(alloc_tensor(&shape))
}

/// Create a tensor of ones.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_ones(shape_ptr: *const i64, ndim: i64) -> i64 {
    let shape = read_shape(shape_ptr, ndim);
    let t = alloc_tensor(&shape);
    let n = (*t).numel as usize;
    for i in 0..n {
        *(*t).data.add(i) = 1.0;
    }
    publish(t)
}

/// Create a tensor with uniform random values in [0, 1).
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_rand(shape_ptr: *const i64, ndim: i64) -> i64 {
    let shape = read_shape(shape_ptr, ndim);
    let t = alloc_tensor(&shape);
    let n = (*t).numel as usize;
    // Simple LCG PRNG (good enough for demos, no external deps).
    let mut seed: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(12345);
    for i in 0..n {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *(*t).data.add(i) = (seed >> 33) as f64 / (1u64 << 31) as f64;
    }
    publish(t)
}

/// Create a tensor with values from standard normal distribution (Box-Muller).
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_randn(shape_ptr: *const i64, ndim: i64) -> i64 {
    let shape = read_shape(shape_ptr, ndim);
    let t = alloc_tensor(&shape);
    let n = (*t).numel as usize;
    let mut seed: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(54321);
    let mut i = 0;
    while i < n {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let u1 = ((seed >> 33) as f64 / (1u64 << 31) as f64).max(1e-10);
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let u2 = (seed >> 33) as f64 / (1u64 << 31) as f64;
        let mag = (-2.0 * u1.ln()).sqrt();
        let angle = 2.0 * std::f64::consts::PI * u2;
        *(*t).data.add(i) = mag * angle.cos();
        i += 1;
        if i < n {
            *(*t).data.add(i) = mag * angle.sin();
            i += 1;
        }
    }
    publish(t)
}

/// Create a tensor from a flat f64 array with given shape.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_from_data(
    data_ptr: *const f64,
    numel: i64,
    shape_ptr: *const i64,
    ndim: i64,
) -> i64 {
    let shape = read_shape(shape_ptr, ndim);
    let t = alloc_tensor(&shape);
    // G4 round 2: too little data zero-filled the rest and too much was
    // dropped, both silently.
    if numel != (*t).numel {
        tensor_panic(&format!(
            "tensor_from_data: {numel} values for shape {shape:?} ({} elements)",
            (*t).numel
        ));
    }
    if numel > 0 {
        ptr::copy_nonoverlapping(data_ptr, (*t).data, numel as usize);
    }
    publish(t)
}

/// Create an NxN identity matrix.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_eye(n: i64) -> i64 {
    let shape = [n, n];
    let t = alloc_tensor(&shape);
    let nu = n as usize;
    for i in 0..nu {
        *(*t).data.add(i * nu + i) = 1.0;
    }
    publish(t)
}

/// Create a 1-D tensor: [start, start+step, start+2*step, ... ) up to end.
/// Arguments are f64 bits as i64 (Kryos slot model).
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_arange(
    start_bits: i64,
    end_bits: i64,
    step_bits: i64,
) -> i64 {
    // The std::tensor wrapper (and the docs) pass start/end/step as plain i64
    // integers, NOT f64 bit patterns -- reading them via f64::from_bits decoded
    // 0/5/1 as subnormal garbage (~1e-322), so every element came out ~0. Read
    // them as integers and widen to f64 for the (f64-valued) sequence.
    let start = start_bits as f64;
    let end = end_bits as f64;
    let step_raw = step_bits as f64;
    if step_raw == 0.0 {
        // A zero step was silently replaced by 1.
        tensor_panic("tensor_arange: step must not be 0");
    }
    let step = step_raw;
    let n = ((end - start) / step).ceil().max(0.0) as usize;
    let shape = [n as i64];
    let t = alloc_tensor(&shape);
    for i in 0..n {
        *(*t).data.add(i) = start + i as f64 * step;
    }
    publish(t)
}

// ── Accessors ───────────────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_ndim(handle: i64) -> i64 {
    (*as_tensor(handle)).ndim
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_numel(handle: i64) -> i64 {
    (*as_tensor(handle)).numel
}

/// Returns shape[dim].
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_shape_dim(handle: i64, dim: i64) -> i64 {
    let t = as_tensor(handle);
    if dim < 0 || dim >= (*t).ndim {
        tensor_panic(&format!("tensor_shape_dim: dimension {dim} out of range for a {}-d tensor", (*t).ndim));
    }
    *(*t).shape.add(dim as usize)
}

/// Get element at flat index. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_get(handle: i64, idx: i64) -> i64 {
    let t = as_tensor(handle);
    if idx < 0 || idx >= (*t).numel {
        // It returned NaN, a value a caller cannot tell from data.
        tensor_panic(&format!("tensor_get: index {idx} out of range for {} elements", (*t).numel));
    }
    (*(*t).data.add(idx as usize)).to_bits() as i64
}

/// Set element at flat index. `val` is f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_set(handle: i64, idx: i64, val: i64) {
    let t = as_tensor(handle);
    if idx < 0 || idx >= (*t).numel {
        // The write was skipped silently.
        tensor_panic(&format!("tensor_set: index {idx} out of range for {} elements", (*t).numel));
    }
    *(*t).data.add(idx as usize) = f64::from_bits(val as u64);
}

// ── Element-wise binary ops ─────────────────────────────────────────

unsafe fn elementwise_binop(a: i64, b: i64, op: fn(f64, f64) -> f64) -> i64 {
    let ta = as_tensor(a);
    let tb = as_tensor(b);
    let na = (*ta).numel as usize;
    let nb = (*tb).numel as usize;
    let sa = std::slice::from_raw_parts((*ta).shape, (*ta).ndim as usize);
    let sb = std::slice::from_raw_parts((*tb).shape, (*tb).ndim as usize);
    // Same shape: element-wise. (Equal element counts with different shapes,
    // `[2,3]` and `[3,2]`, paired elements that do not correspond.)
    if sa == sb {
        let shape = std::slice::from_raw_parts((*ta).shape, (*ta).ndim as usize);
        let t = alloc_tensor(shape);
        for i in 0..na {
            *(*t).data.add(i) = op(*(*ta).data.add(i), *(*tb).data.add(i));
        }
        return publish(t);
    }
    // Scalar broadcast: if one is a single element.
    if nb == 1 {
        let scalar = *(*tb).data;
        let shape = std::slice::from_raw_parts((*ta).shape, (*ta).ndim as usize);
        let t = alloc_tensor(shape);
        for i in 0..na {
            *(*t).data.add(i) = op(*(*ta).data.add(i), scalar);
        }
        return publish(t);
    }
    if na == 1 {
        let scalar = *(*ta).data;
        let shape = std::slice::from_raw_parts((*tb).shape, (*tb).ndim as usize);
        let t = alloc_tensor(shape);
        for i in 0..nb {
            *(*t).data.add(i) = op(scalar, *(*tb).data.add(i));
        }
        return publish(t);
    }
    // G4 round 2: mismatched shapes were truncated to the shorter length.
    tensor_panic(&format!("tensor: shapes {sa:?} and {sb:?} do not match (and neither is a single element)"))
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_add(a: i64, b: i64) -> i64 {
    elementwise_binop(a, b, |x, y| x + y)
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_sub(a: i64, b: i64) -> i64 {
    elementwise_binop(a, b, |x, y| x - y)
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_mul(a: i64, b: i64) -> i64 {
    elementwise_binop(a, b, |x, y| x * y)
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_div(a: i64, b: i64) -> i64 {
    elementwise_binop(a, b, |x, y| x / y)
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_pow(a: i64, b: i64) -> i64 {
    elementwise_binop(a, b, |x, y| x.powf(y))
}

/// Scalar multiply: tensor * scalar. `scalar_bits` is f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_scale(handle: i64, scalar_bits: i64) -> i64 {
    let scalar = f64::from_bits(scalar_bits as u64);
    let t = as_tensor(handle);
    let n = (*t).numel as usize;
    let shape = std::slice::from_raw_parts((*t).shape, (*t).ndim as usize);
    let out = alloc_tensor(shape);
    for i in 0..n {
        *(*out).data.add(i) = *(*t).data.add(i) * scalar;
    }
    publish(out)
}

// ── Unary ops ───────────────────────────────────────────────────────

unsafe fn elementwise_unary(handle: i64, op: fn(f64) -> f64) -> i64 {
    let t = as_tensor(handle);
    let n = (*t).numel as usize;
    let shape = std::slice::from_raw_parts((*t).shape, (*t).ndim as usize);
    let out = alloc_tensor(shape);
    for i in 0..n {
        *(*out).data.add(i) = op(*(*t).data.add(i));
    }
    publish(out)
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_exp(h: i64) -> i64 {
    elementwise_unary(h, |x| x.exp())
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_log(h: i64) -> i64 {
    elementwise_unary(h, |x| x.ln())
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_sqrt(h: i64) -> i64 {
    elementwise_unary(h, |x| x.sqrt())
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_tanh(h: i64) -> i64 {
    elementwise_unary(h, |x| x.tanh())
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_sigmoid(h: i64) -> i64 {
    elementwise_unary(h, |x| 1.0 / (1.0 + (-x).exp()))
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_relu(h: i64) -> i64 {
    elementwise_unary(h, |x| x.max(0.0))
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_neg(h: i64) -> i64 {
    elementwise_unary(h, |x| -x)
}

// ── Reductions ──────────────────────────────────────────────────────

/// Sum all elements. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_sum(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    let mut acc = 0.0f64;
    for i in 0..n {
        acc += *(*t).data.add(i);
    }
    acc.to_bits() as i64
}

/// Mean of all elements. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_mean(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    if n == 0 {
        // It returned a sentinel indistinguishable from a result.
        tensor_panic("tensor_mean: empty tensor");
    }
    let sum = f64::from_bits(kryos_tensor_sum(h) as u64);
    (sum / n as f64).to_bits() as i64
}

/// Max element. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_max(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    if n == 0 {
        // It returned a sentinel indistinguishable from a result.
        tensor_panic("tensor_max: empty tensor");
    }
    let mut m = *(*t).data;
    for i in 1..n {
        let v = *(*t).data.add(i);
        if v > m {
            m = v;
        }
    }
    m.to_bits() as i64
}

/// Min element. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_min(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    if n == 0 {
        // It returned a sentinel indistinguishable from a result.
        tensor_panic("tensor_min: empty tensor");
    }
    let mut m = *(*t).data;
    for i in 1..n {
        let v = *(*t).data.add(i);
        if v < m {
            m = v;
        }
    }
    m.to_bits() as i64
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_argmax(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    if n == 0 {
        // It returned a sentinel indistinguishable from a result.
        tensor_panic("tensor_argmax: empty tensor");
    }
    let mut best = 0;
    let mut best_val = *(*t).data;
    for i in 1..n {
        let v = *(*t).data.add(i);
        if v > best_val {
            best = i;
            best_val = v;
        }
    }
    best as i64
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_argmin(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    if n == 0 {
        // It returned a sentinel indistinguishable from a result.
        tensor_panic("tensor_argmin: empty tensor");
    }
    let mut best = 0;
    let mut best_val = *(*t).data;
    for i in 1..n {
        let v = *(*t).data.add(i);
        if v < best_val {
            best = i;
            best_val = v;
        }
    }
    best as i64
}

// ── Linear algebra ──────────────────────────────────────────────────

/// Matrix multiplication. Supports 2D×2D, 2D×1D, 1D×2D.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_matmul(a: i64, b: i64) -> i64 {
    let ta = as_tensor(a);
    let tb = as_tensor(b);
    let a_ndim = (*ta).ndim as usize;
    let b_ndim = (*tb).ndim as usize;

    // 2D x 2D: [M,K] x [K,N] -> [M,N]
    if a_ndim == 2 && b_ndim == 2 {
        let m = *(*ta).shape as usize;
        let k = *(*ta).shape.add(1) as usize;
        let k2 = *(*tb).shape as usize;
        let n = *(*tb).shape.add(1) as usize;
        if k != k2 {
            tensor_panic(&format!("tensor_matmul: inner dimensions differ ({k} vs {k2})"));
        }
        let shape = [m as i64, n as i64];
        let out = alloc_tensor(&shape);
        for i in 0..m {
            for j in 0..n {
                let mut sum = 0.0;
                for p in 0..k {
                    sum += *(*ta).data.add(i * k + p) * *(*tb).data.add(p * n + j);
                }
                *(*out).data.add(i * n + j) = sum;
            }
        }
        return publish(out);
    }

    // 2D x 1D: [M,K] x [K] -> [M]
    if a_ndim == 2 && b_ndim == 1 {
        let m = *(*ta).shape as usize;
        let k = *(*ta).shape.add(1) as usize;
        if (*tb).numel as usize != k {
            tensor_panic(&format!("tensor_matmul: inner dimensions differ ({k} vs {})", (*tb).numel));
        }
        let shape = [m as i64];
        let out = alloc_tensor(&shape);
        for i in 0..m {
            let mut sum = 0.0;
            for p in 0..k {
                sum += *(*ta).data.add(i * k + p) * *(*tb).data.add(p);
            }
            *(*out).data.add(i) = sum;
        }
        return publish(out);
    }

    // 1D x 1D: dot product -> scalar (1-element tensor)
    if a_ndim == 1 && b_ndim == 1 {
        let n = (*ta).numel as usize;
        if (*tb).numel as usize != n {
            tensor_panic(&format!("tensor_matmul: vector lengths differ ({n} vs {})", (*tb).numel));
        }
        let shape = [1i64];
        let out = alloc_tensor(&shape);
        let mut sum = 0.0;
        for i in 0..n {
            sum += *(*ta).data.add(i) * *(*tb).data.add(i);
        }
        *(*out).data = sum;
        return publish(out);
    }

    tensor_panic(&format!("tensor_matmul: unsupported operand ranks ({a_ndim}-d x {b_ndim}-d)"))
}

/// Transpose a 2D tensor.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_transpose(h: i64) -> i64 {
    let t = as_tensor(h);
    if (*t).ndim <= 1 {
        // A vector's transpose is itself: return an independent copy (returning
        // the input handle aliased it and double-freed).
        let shape: Vec<i64> = (0..(*t).ndim as usize).map(|i| *(*t).shape.add(i)).collect();
        let out = alloc_tensor(&shape);
        let numel = (*t).numel as usize;
        if numel > 0 {
            ptr::copy_nonoverlapping((*t).data, (*out).data, numel);
        }
        return publish(out);
    }
    if (*t).ndim != 2 {
        // G4 round 2: a 3-D "transpose" returned an unchanged copy.
        tensor_panic(&format!("tensor_transpose: needs a 1-d or 2-d tensor, got {} dimensions", (*t).ndim));
    }
    let rows = *(*t).shape as usize;
    let cols = *(*t).shape.add(1) as usize;
    let shape = [cols as i64, rows as i64];
    let out = alloc_tensor(&shape);
    for i in 0..rows {
        for j in 0..cols {
            *(*out).data.add(j * rows + i) = *(*t).data.add(i * cols + j);
        }
    }
    publish(out)
}

// ── Shape ops ───────────────────────────────────────────────────────

/// Reshape tensor. Data is shared (copied), shape changes.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_reshape(
    h: i64,
    new_shape_ptr: *const i64,
    new_ndim: i64,
) -> i64 {
    let t = as_tensor(h);
    let mut new_shape = read_shape(new_shape_ptr, new_ndim);
    let numel = (*t).numel as usize;

    // Handle -1 (infer dimension).
    let mut infer_idx: Option<usize> = None;
    let mut known_prod: i64 = 1;
    for (i, &s) in new_shape.iter().enumerate() {
        if s == -1 {
            infer_idx = Some(i);
        } else {
            known_prod = known_prod.wrapping_mul(s);
        }
    }
    if let Some(idx) = infer_idx {
        if known_prod > 0 && numel as i64 % known_prod == 0 {
            new_shape[idx] = numel as i64 / known_prod;
        }
    }

    let out = alloc_tensor(&new_shape);
    // A reshape that changes the element count truncated or zero-filled.
    if (*out).numel as usize != numel {
        tensor_panic(&format!(
            "tensor_reshape: cannot reshape {numel} elements to {new_shape:?}"
        ));
    }
    if numel > 0 {
        ptr::copy_nonoverlapping((*t).data, (*out).data, numel);
    }
    publish(out)
}

/// Flatten to 1D.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_flatten(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel;
    let shape = [n];
    let out = alloc_tensor(&shape);
    ptr::copy_nonoverlapping((*t).data, (*out).data, n as usize);
    publish(out)
}

// ── ML ops ──────────────────────────────────────────────────────────

/// Softmax along the last dimension.
/// For a 1D tensor, softmax is over all elements.
/// For a 2D tensor, softmax is per-row.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_softmax(h: i64, dim: i64) -> i64 {
    let t = as_tensor(h);
    let ndim = (*t).ndim as usize;
    // Only the last dimension is implemented; another `dim` was ignored.
    if dim != -1 && dim != (ndim as i64 - 1).max(0) {
        tensor_panic(&format!("tensor_softmax: only the last dimension (-1 or {}) is supported, got {dim}", (ndim as i64 - 1).max(0)));
    }
    let shape = std::slice::from_raw_parts((*t).shape, ndim);
    let out = alloc_tensor(shape);
    let n = (*t).numel as usize;

    if ndim <= 1 {
        // Softmax over all elements.
        let mut max_val = f64::NEG_INFINITY;
        for i in 0..n {
            let v = *(*t).data.add(i);
            if v > max_val {
                max_val = v;
            }
        }
        let mut sum_exp = 0.0;
        for i in 0..n {
            let e = (*(*t).data.add(i) - max_val).exp();
            *(*out).data.add(i) = e;
            sum_exp += e;
        }
        for i in 0..n {
            *(*out).data.add(i) /= sum_exp;
        }
    } else {
        // Per-row softmax for 2D.
        // Every row of the LAST dimension: numel / cols rows (for 3-d and
        // up, shape[0] rows covered only the first slice).
        let cols = shape[ndim - 1] as usize;
        let rows = if cols == 0 { 0 } else { n / cols };
        for r in 0..rows {
            let off = r * cols;
            let mut max_val = f64::NEG_INFINITY;
            for c in 0..cols {
                let v = *(*t).data.add(off + c);
                if v > max_val {
                    max_val = v;
                }
            }
            let mut sum_exp = 0.0;
            for c in 0..cols {
                let e = (*(*t).data.add(off + c) - max_val).exp();
                *(*out).data.add(off + c) = e;
                sum_exp += e;
            }
            for c in 0..cols {
                *(*out).data.add(off + c) /= sum_exp;
            }
        }
    }
    publish(out)
}

/// Cross-entropy loss. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_cross_entropy(logits: i64, targets: i64) -> i64 {
    let tl = as_tensor(logits);
    let tt = as_tensor(targets);
    // 1D logits are one sample of `shape[0]` classes; 2D are `[batch, classes]`.
    // G4-V3: a 3D `[1, 5, 0]` took batch/classes from the first two dims while
    // the data was empty -> out-of-bounds read; any other rank softmaxes over a
    // different axis than the one indexed, so it is rejected, not guessed.
    let (batch, classes) = match (*tl).ndim {
        1 => (1usize, *(*tl).shape as usize),
        2 => (*(*tl).shape as usize, *(*tl).shape.add(1) as usize),
        n => tensor_panic(&format!(
            "tensor_cross_entropy: logits must be [classes] or [batch, classes], got {n} dimensions"
        )),
    };
    if batch == 0 || classes == 0 {
        tensor_panic(&format!(
            "tensor_cross_entropy: empty logits (batch {batch}, classes {classes})"
        ));
    }
    if (*tt).numel as usize != batch {
        // Extra targets were ignored silently.
        tensor_panic(&format!(
            "tensor_cross_entropy: {} targets for a batch of {batch}",
            (*tt).numel
        ));
    }
    // A target that is not a class index (negative, fractional, NaN, or past
    // the last class) was skipped, so the loss silently ignored that sample.
    let mut cls_of = Vec::with_capacity(batch);
    for b in 0..batch {
        let t = *(*tt).data.add(b);
        if !(t >= 0.0 && t < classes as f64 && t.fract() == 0.0) {
            tensor_panic(&format!(
                "tensor_cross_entropy: target {t} of sample {b} is not a class index in 0..{classes}"
            ));
        }
        cls_of.push(t as usize);
    }
    let probs_h = kryos_tensor_softmax(logits, -1);
    let probs = as_tensor(probs_h);
    let mut loss = 0.0f64;
    for (b, cls) in cls_of.into_iter().enumerate() {
        let p = *(*probs).data.add(b * classes + cls);
        loss -= p.max(1e-12).ln();
    }
    kryos_tensor_free(probs_h);
    (loss / batch as f64).to_bits() as i64
}

/// Mean squared error loss. Returns f64 bits as i64.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_mse_loss(a: i64, b: i64) -> i64 {
    let ta = as_tensor(a);
    let tb = as_tensor(b);
    // Mismatched lengths compared a prefix, and an empty pair returned 0.
    if (*ta).numel != (*tb).numel {
        tensor_panic(&format!("tensor_mse_loss: {} and {} elements", (*ta).numel, (*tb).numel));
    }
    let n = (*ta).numel as usize;
    if n == 0 {
        tensor_panic("tensor_mse_loss: empty tensors");
    }
    let mut sum = 0.0f64;
    for i in 0..n {
        let diff = *(*ta).data.add(i) - *(*tb).data.add(i);
        sum += diff * diff;
    }
    (sum / n as f64).to_bits() as i64
}

// ── String conversion ───────────────────────────────────────────────

/// Convert tensor to a string representation. Returns a KryosString handle.
#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_to_string(h: i64) -> i64 {
    let t = as_tensor(h);
    let n = (*t).numel as usize;
    let ndim = (*t).ndim as usize;
    let shape: Vec<i64> = if ndim > 0 {
        std::slice::from_raw_parts((*t).shape, ndim).to_vec()
    } else {
        vec![]
    };

    let mut s = String::from("tensor(");
    if ndim == 1 {
        s.push('[');
        for i in 0..n {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(&format!("{:.4}", *(*t).data.add(i)));
        }
        s.push(']');
    } else if ndim == 2 {
        let rows = shape[0] as usize;
        let cols = shape[1] as usize;
        s.push('[');
        for r in 0..rows {
            if r > 0 {
                s.push_str(", ");
            }
            s.push('[');
            for c in 0..cols {
                if c > 0 {
                    s.push_str(", ");
                }
                s.push_str(&format!("{:.4}", *(*t).data.add(r * cols + c)));
            }
            s.push(']');
        }
        s.push(']');
    } else {
        // Generic: just print flat data.
        s.push('[');
        for i in 0..n.min(20) {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(&format!("{:.4}", *(*t).data.add(i)));
        }
        if n > 20 {
            s.push_str(", ...");
        }
        s.push(']');
    }
    s.push_str(", shape=[");
    for (i, &d) in shape.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push_str(&d.to_string());
    }
    s.push_str("])");

    crate::string::kryos_string_new(s.as_ptr(), s.len() as i64) as i64
}

// ── Cleanup ─────────────────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "C" fn kryos_tensor_free(h: i64) {
    if h == 0 {
        return;
    }
    // Deferred while another thread's native holds the tensor pinned.
    LIVE_TENSORS.free(h as usize, |addr| unsafe { destroy_tensor(addr as *mut KryosTensor) });
}

unsafe fn destroy_tensor(t: *mut KryosTensor) {
    let n = (*t).numel as usize;
    if !(*t).data.is_null() && n > 0 {
        dealloc((*t).data as *mut u8, tensor_layout(n));
    }
    let ndim = (*t).ndim as usize;
    if !(*t).shape.is_null() && ndim > 0 {
        dealloc((*t).shape as *mut u8, shape_layout(ndim));
    }
    dealloc(t as *mut u8, Layout::new::<KryosTensor>());
}
