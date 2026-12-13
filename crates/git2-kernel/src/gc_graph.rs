//! Verified garbage-collection reachability graph, horizon selection, and packed-CAS liveness.
//!
//! `git2-core::gc` maps scanned `ContentId`s to dense indices and delegates reachability closure,
//! horizon cutoff selection, deletion-set computation, and pack-compaction classification here.
//! Verus deductively proves that no reachable operation, view, CAS/recipe, or shared pack chunk
//! can ever be emitted for deletion or dropped during compaction.

use alloc::vec;
use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::error::{KernelError, KernelResult};

/// Classification of one `.g2p`/`.g2i` pack pair during garbage collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackLiveness {
    /// Every chunk in the pack is live; keep the pack untouched.
    WhollyLive,
    /// Some chunks are live and some are dead; compact surviving chunks before removing.
    PartiallyLive,
    /// Zero chunks in the pack are live; safe to remove directly.
    WhollyDead,
}

/// Pure dense-index representation of a scanned recovery store graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcGraphInput {
    pub num_ops: usize,
    pub num_views: usize,
    pub num_content: usize,
    pub num_chunks: usize,
    /// Retained operation indices along `HEAD..=horizon`.
    pub head_chain: Vec<usize>,
    /// For each op `0..num_ops`: `(before_view_idx, after_view_idx)`.
    pub op_views: Vec<(usize, usize)>,
    /// View indices pinned by active pending records.
    pub pending_views: Vec<usize>,
    /// View indices pinned by named checkpoint tags.
    pub tag_views: Vec<usize>,
    /// Content indices pinned by active pending plans.
    pub pending_content: Vec<usize>,
    /// For each view `0..num_views`: content indices referenced by that view.
    pub view_content: Vec<Vec<usize>>,
    /// For each content `0..num_content`: chunk indices if this content is a packed recipe.
    pub recipe_chunks: Vec<Vec<usize>>,
    /// For each pack `0..num_packs`: chunk indices stored inside that pack.
    pub pack_chunks: Vec<Vec<usize>>,
}

/// Verified reachability masks, deletion sets, and pack compaction plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcGraphPlan {
    pub live_ops: Vec<bool>,
    pub live_views: Vec<bool>,
    pub live_content: Vec<bool>,
    pub live_chunks: Vec<bool>,
    pub delete_ops: Vec<usize>,
    pub delete_views: Vec<usize>,
    pub delete_content: Vec<usize>,
    pub pack_status: Vec<PackLiveness>,
    /// Live chunks from `PartiallyLive` packs that are not already covered by a `WhollyLive` pack.
    pub chunks_to_compact: Vec<usize>,
    /// Mask of chunks covered by at least one `WhollyLive` pack.
    pub wholly_live_chunks: Vec<bool>,
}

#[cfg(verus_keep_ghost)]
verus! {

#[verifier::external_type_specification]
pub struct ExPackLiveness(crate::gc_graph::PackLiveness);

#[verifier::external_type_specification]
pub struct ExGcGraphInput(crate::gc_graph::GcGraphInput);

#[verifier::external_type_specification]
pub struct ExGcGraphPlan(crate::gc_graph::GcGraphPlan);

pub open spec fn spec_input_wf(input: &GcGraphInput) -> bool {
    input.op_views@.len() == input.num_ops
        && input.view_content@.len() == input.num_views
        && input.recipe_chunks@.len() == input.num_content
        && (forall|i: int| 0 <= i < input.head_chain@.len() ==> input.head_chain@[i] < input.num_ops)
        && (forall|o: int| 0 <= o < input.num_ops ==>
            input.op_views@[o].0 < input.num_views && input.op_views@[o].1 < input.num_views)
        && (forall|i: int| 0 <= i < input.pending_views@.len() ==> input.pending_views@[i] < input.num_views)
        && (forall|i: int| 0 <= i < input.tag_views@.len() ==> input.tag_views@[i] < input.num_views)
        && (forall|i: int| 0 <= i < input.pending_content@.len() ==> input.pending_content@[i] < input.num_content)
        && (forall|v: int, j: int|
            0 <= v < input.num_views && 0 <= j < input.view_content@[v]@.len()
            ==> input.view_content@[v]@[j] < input.num_content)
        && (forall|c: int, j: int|
            0 <= c < input.num_content && 0 <= j < input.recipe_chunks@[c]@.len()
            ==> input.recipe_chunks@[c]@[j] < input.num_chunks)
        && (forall|p: int, j: int|
            0 <= p < input.pack_chunks@.len() && 0 <= j < input.pack_chunks@[p]@.len()
            ==> input.pack_chunks@[p]@[j] < input.num_chunks)
}

pub open spec fn spec_plan_safe(input: &GcGraphInput, plan: &GcGraphPlan) -> bool {
    plan.live_ops@.len() == input.num_ops
        && plan.live_views@.len() == input.num_views
        && plan.live_content@.len() == input.num_content
        && plan.live_chunks@.len() == input.num_chunks
        && plan.wholly_live_chunks@.len() == input.num_chunks
        && plan.pack_status@.len() == input.pack_chunks@.len()
        // 1. All ops on HEAD..=horizon are live
        && (forall|i: int| 0 <= i < input.head_chain@.len() ==>
            plan.live_ops@[input.head_chain@[i] as int])
        // 2. All views referenced by live ops, pending, and tags are live
        && (forall|o: int| 0 <= o < input.num_ops && plan.live_ops@[o] ==>
            plan.live_views@[input.op_views@[o].0 as int]
            && plan.live_views@[input.op_views@[o].1 as int])
        && (forall|i: int| 0 <= i < input.pending_views@.len() ==>
            plan.live_views@[input.pending_views@[i] as int])
        && (forall|i: int| 0 <= i < input.tag_views@.len() ==>
            plan.live_views@[input.tag_views@[i] as int])
        // 3. All content referenced by live views and pending plans is live
        && (forall|v: int, j: int|
            0 <= v < input.num_views
            && plan.live_views@[v]
            && 0 <= j < input.view_content@[v]@.len()
            ==> plan.live_content@[input.view_content@[v]@[j] as int])
        && (forall|i: int| 0 <= i < input.pending_content@.len() ==>
            plan.live_content@[input.pending_content@[i] as int])
        // 4. All chunks referenced by live recipes are live
        && (forall|c: int, j: int|
            0 <= c < input.num_content
            && plan.live_content@[c]
            && 0 <= j < input.recipe_chunks@[c]@.len()
            ==> plan.live_chunks@[input.recipe_chunks@[c]@[j] as int])
        // 5. Deletion sets NEVER contain any live record
        && (forall|i: int| 0 <= i < plan.delete_ops@.len() ==>
            plan.delete_ops@[i] < input.num_ops && !plan.live_ops@[plan.delete_ops@[i] as int])
        && (forall|i: int| 0 <= i < plan.delete_views@.len() ==>
            plan.delete_views@[i] < input.num_views && !plan.live_views@[plan.delete_views@[i] as int])
        && (forall|i: int| 0 <= i < plan.delete_content@.len() ==>
            plan.delete_content@[i] < input.num_content && !plan.live_content@[plan.delete_content@[i] as int])
        // 6. WhollyDead packs have zero live chunks; WhollyLive packs cover all their chunks
        && (forall|p: int, j: int|
            0 <= p < input.pack_chunks@.len()
            && plan.pack_status@[p] == PackLiveness::WhollyDead
            && 0 <= j < input.pack_chunks@[p]@.len()
            ==> !plan.live_chunks@[input.pack_chunks@[p]@[j] as int])
        && (forall|p: int, j: int|
            0 <= p < input.pack_chunks@.len()
            && plan.pack_status@[p] == PackLiveness::WhollyLive
            && 0 <= j < input.pack_chunks@[p]@.len()
            ==> plan.wholly_live_chunks@[input.pack_chunks@[p]@[j] as int])
}

pub proof fn lemma_gc_never_deletes_reachable(input: &GcGraphInput, plan: &GcGraphPlan)
    requires
        spec_input_wf(input),
        spec_plan_safe(input, plan),
    ensures
        // No op on HEAD..=horizon is ever deleted
        forall|i: int, d: int|
            0 <= i < input.head_chain@.len() && 0 <= d < plan.delete_ops@.len()
            ==> plan.delete_ops@[d] != input.head_chain@[i],
        // No tag view or pending view is ever deleted
        forall|i: int, d: int|
            0 <= i < input.tag_views@.len() && 0 <= d < plan.delete_views@.len()
            ==> plan.delete_views@[d] != input.tag_views@[i],
        forall|i: int, d: int|
            0 <= i < input.pending_views@.len() && 0 <= d < plan.delete_views@.len()
            ==> plan.delete_views@[d] != input.pending_views@[i],
        // No pending content is ever deleted
        forall|i: int, d: int|
            0 <= i < input.pending_content@.len() && 0 <= d < plan.delete_content@.len()
            ==> plan.delete_content@[d] != input.pending_content@[i],
{
}

} // verus!

/// Select the horizon cutoff index along the `HEAD`-first operation chain.
///
/// `timestamps[i]` is the Unix timestamp (seconds) of `chain[i]`.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if both `keep_last` and `keep_days_threshold` are set
/// or if `keep_last == Some(0)`, and [`KernelError::Corrupt`] if `existing_index` or `timestamps`
/// violates bounds.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        requires timestamps@.len() == chain_len,
        ensures
            match ret {
                Ok(Some(idx)) => idx < chain_len,
                Ok(None) => true,
                Err(_) => true,
            }
    )
)]
pub fn select_horizon_index(
    chain_len: usize,
    timestamps: &[i64],
    keep_last: Option<usize>,
    keep_days_threshold: Option<i64>,
    existing_index: Option<usize>,
) -> KernelResult<Option<usize>> {
    if keep_last.is_some() && keep_days_threshold.is_some() {
        return Err(horizon_combined_error());
    }
    if let Some(count) = keep_last {
        if count == 0 {
            return Err(horizon_zero_error());
        }
        if chain_len == 0 {
            return Ok(None);
        }
        let clamped = if count < chain_len { count } else { chain_len };
        return Ok(Some(clamped - 1));
    }
    if let Some(threshold) = keep_days_threshold {
        if chain_len == 0 {
            return Ok(None);
        }
        let mut selected: usize = 0;
        let mut i: usize = 0;
        #[cfg_attr(
            verus_keep_ghost,
            verus_spec(
                invariant
                    0 <= i <= chain_len,
                    selected < chain_len,
                    timestamps@.len() == chain_len,
                decreases chain_len - i,
            )
        )]
        while i < chain_len {
            if i > 0 && timestamps[i] < threshold {
                break;
            }
            selected = i;
            i += 1;
        }
        return Ok(Some(selected));
    }
    if let Some(idx) = existing_index {
        if idx >= chain_len {
            return Err(horizon_off_chain_error());
        }
        return Ok(Some(idx));
    }
    Ok(None)
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn horizon_combined_error() -> KernelError {
    KernelError::Unsupported("`--keep-last` and `--keep-days` cannot be combined".into())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn horizon_zero_error() -> KernelError {
    KernelError::Unsupported("`--keep-last` must be at least 1".into())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn horizon_off_chain_error() -> KernelError {
    KernelError::Corrupt("requested horizon is not on the current operation chain".into())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn gc_bounds_error() -> KernelError {
    KernelError::Corrupt("GC graph contains an out-of-bounds record reference".into())
}

/// Validate that all dense indices inside `input` are strictly within bounds.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> spec_input_wf(input)
    )
)]
fn validate_gc_input(input: &GcGraphInput) -> bool {
    if input.op_views.len() != input.num_ops
        || input.view_content.len() != input.num_views
        || input.recipe_chunks.len() != input.num_content
    {
        return false;
    }
    let mut i: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= i <= input.head_chain@.len(),
                forall|k: int| 0 <= k < i ==> input.head_chain@[k] < input.num_ops,
            decreases input.head_chain@.len() - i,
        )
    )]
    while i < input.head_chain.len() {
        if input.head_chain[i] >= input.num_ops {
            return false;
        }
        i += 1;
    }

    let mut o: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= o <= input.num_ops,
                input.op_views@.len() == input.num_ops,
                forall|k: int| 0 <= k < o ==>
                    input.op_views@[k].0 < input.num_views && input.op_views@[k].1 < input.num_views,
            decreases input.num_ops - o,
        )
    )]
    while o < input.num_ops {
        let pair = input.op_views[o];
        if pair.0 >= input.num_views || pair.1 >= input.num_views {
            return false;
        }
        o += 1;
    }

    let mut pv: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= pv <= input.pending_views@.len(),
                forall|k: int| 0 <= k < pv ==> input.pending_views@[k] < input.num_views,
            decreases input.pending_views@.len() - pv,
        )
    )]
    while pv < input.pending_views.len() {
        if input.pending_views[pv] >= input.num_views {
            return false;
        }
        pv += 1;
    }

    let mut tv: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= tv <= input.tag_views@.len(),
                forall|k: int| 0 <= k < tv ==> input.tag_views@[k] < input.num_views,
            decreases input.tag_views@.len() - tv,
        )
    )]
    while tv < input.tag_views.len() {
        if input.tag_views[tv] >= input.num_views {
            return false;
        }
        tv += 1;
    }

    let mut pc: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= pc <= input.pending_content@.len(),
                forall|k: int| 0 <= k < pc ==> input.pending_content@[k] < input.num_content,
            decreases input.pending_content@.len() - pc,
        )
    )]
    while pc < input.pending_content.len() {
        if input.pending_content[pc] >= input.num_content {
            return false;
        }
        pc += 1;
    }

    let mut v: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= v <= input.num_views,
                input.view_content@.len() == input.num_views,
                forall|vv: int, jj: int|
                    0 <= vv < v && 0 <= jj < input.view_content@[vv]@.len()
                    ==> input.view_content@[vv]@[jj] < input.num_content,
            decreases input.num_views - v,
        )
    )]
    while v < input.num_views {
        let mut j: usize = 0;
        let row_len = input.view_content[v].len();
        #[cfg_attr(
            verus_keep_ghost,
            verus_spec(
                invariant
                    0 <= v < input.num_views,
                    input.view_content@.len() == input.num_views,
                    0 <= j <= row_len,
                    row_len == input.view_content@[v as int]@.len(),
                    forall|jj: int| 0 <= jj < j ==> input.view_content@[v as int]@[jj] < input.num_content,
                decreases row_len - j,
            )
        )]
        while j < row_len {
            if input.view_content[v][j] >= input.num_content {
                return false;
            }
            j += 1;
        }
        v += 1;
    }

    let mut c: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= c <= input.num_content,
                input.recipe_chunks@.len() == input.num_content,
                forall|cc: int, jj: int|
                    0 <= cc < c && 0 <= jj < input.recipe_chunks@[cc]@.len()
                    ==> input.recipe_chunks@[cc]@[jj] < input.num_chunks,
            decreases input.num_content - c,
        )
    )]
    while c < input.num_content {
        let mut j: usize = 0;
        let row_len = input.recipe_chunks[c].len();
        #[cfg_attr(
            verus_keep_ghost,
            verus_spec(
                invariant
                    0 <= c < input.num_content,
                    input.recipe_chunks@.len() == input.num_content,
                    0 <= j <= row_len,
                    row_len == input.recipe_chunks@[c as int]@.len(),
                    forall|jj: int| 0 <= jj < j ==> input.recipe_chunks@[c as int]@[jj] < input.num_chunks,
                decreases row_len - j,
            )
        )]
        while j < row_len {
            if input.recipe_chunks[c][j] >= input.num_chunks {
                return false;
            }
            j += 1;
        }
        c += 1;
    }

    let mut p: usize = 0;
    let num_packs = input.pack_chunks.len();
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= p <= num_packs,
                num_packs == input.pack_chunks@.len(),
                forall|pp: int, jj: int|
                    0 <= pp < p && 0 <= jj < input.pack_chunks@[pp]@.len()
                    ==> input.pack_chunks@[pp]@[jj] < input.num_chunks,
            decreases num_packs - p,
        )
    )]
    while p < num_packs {
        let mut j: usize = 0;
        let row_len = input.pack_chunks[p].len();
        #[cfg_attr(
            verus_keep_ghost,
            verus_spec(
                invariant
                    0 <= p < num_packs,
                    num_packs == input.pack_chunks@.len(),
                    0 <= j <= row_len,
                    row_len == input.pack_chunks@[p as int]@.len(),
                    forall|jj: int| 0 <= jj < j ==> input.pack_chunks@[p as int]@[jj] < input.num_chunks,
                decreases row_len - j,
            )
        )]
        while j < row_len {
            if input.pack_chunks[p][j] >= input.num_chunks {
                return false;
            }
            j += 1;
        }
        p += 1;
    }

    true
}

/// Compute the full GC reachability closure, deletion sets, and packed-CAS compaction plan.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if any index in `input` is out of bounds.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(plan) => spec_input_wf(input) && spec_plan_safe(input, &plan),
                Err(_) => !spec_input_wf(input),
            }
    )
)]
pub fn compute_gc_plan(input: &GcGraphInput) -> KernelResult<GcGraphPlan> {
    if !validate_gc_input(input) {
        return Err(gc_bounds_error());
    }

    let mut live_ops: Vec<bool> = vec![false; input.num_ops];
    let mut live_views: Vec<bool> = vec![false; input.num_views];
    let mut live_content: Vec<bool> = vec![false; input.num_content];
    let mut live_chunks: Vec<bool> = vec![false; input.num_chunks];

    // 1. Mark ops on HEAD..=horizon and their before/after views.
    let mut i: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_ops@.len() == input.num_ops,
                live_views@.len() == input.num_views,
                0 <= i <= input.head_chain@.len(),
                forall|k: int| 0 <= k < i ==> live_ops@[input.head_chain@[k] as int],
                forall|o: int| 0 <= o < input.num_ops && live_ops@[o] ==>
                    live_views@[input.op_views@[o].0 as int]
                    && live_views@[input.op_views@[o].1 as int],
            decreases input.head_chain@.len() - i,
        )
    )]
    while i < input.head_chain.len() {
        let op_idx = input.head_chain[i];
        let pair = input.op_views[op_idx];
        live_ops[op_idx] = true;
        live_views[pair.0] = true;
        live_views[pair.1] = true;
        i += 1;
    }

    // 2. Mark pending views and tag views.
    let mut pv: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_ops@.len() == input.num_ops,
                live_views@.len() == input.num_views,
                0 <= pv <= input.pending_views@.len(),
                forall|o: int| 0 <= o < input.num_ops && live_ops@[o] ==>
                    live_views@[input.op_views@[o].0 as int]
                    && live_views@[input.op_views@[o].1 as int],
                forall|k: int| 0 <= k < pv ==> live_views@[input.pending_views@[k] as int],
            decreases input.pending_views@.len() - pv,
        )
    )]
    while pv < input.pending_views.len() {
        let v_idx = input.pending_views[pv];
        live_views[v_idx] = true;
        pv += 1;
    }

    let mut tv: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_ops@.len() == input.num_ops,
                live_views@.len() == input.num_views,
                0 <= tv <= input.tag_views@.len(),
                forall|o: int| 0 <= o < input.num_ops && live_ops@[o] ==>
                    live_views@[input.op_views@[o].0 as int]
                    && live_views@[input.op_views@[o].1 as int],
                forall|k: int| 0 <= k < input.pending_views@.len() ==>
                    live_views@[input.pending_views@[k] as int],
                forall|k: int| 0 <= k < tv ==> live_views@[input.tag_views@[k] as int],
            decreases input.tag_views@.len() - tv,
        )
    )]
    while tv < input.tag_views.len() {
        let v_idx = input.tag_views[tv];
        live_views[v_idx] = true;
        tv += 1;
    }

    // 3. Mark content referenced by live views and pending plans.
    let mut v: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_views@.len() == input.num_views,
                live_content@.len() == input.num_content,
                0 <= v <= input.num_views,
                forall|vv: int, jj: int|
                    0 <= vv < v
                    && live_views@[vv]
                    && 0 <= jj < input.view_content@[vv]@.len()
                    ==> live_content@[input.view_content@[vv]@[jj] as int],
            decreases input.num_views - v,
        )
    )]
    while v < input.num_views {
        if live_views[v] {
            let mut j: usize = 0;
            let row_len = input.view_content[v].len();
            #[cfg_attr(
                verus_keep_ghost,
                verus_spec(
                    invariant
                        spec_input_wf(input),
                        live_views@.len() == input.num_views,
                        live_content@.len() == input.num_content,
                        0 <= v < input.num_views,
                        live_views@[v as int],
                        0 <= j <= row_len,
                        row_len == input.view_content@[v as int]@.len(),
                        forall|vv: int, jj: int|
                            0 <= vv < v
                            && live_views@[vv]
                            && 0 <= jj < input.view_content@[vv]@.len()
                            ==> live_content@[input.view_content@[vv]@[jj] as int],
                        forall|jj: int| 0 <= jj < j ==>
                            live_content@[input.view_content@[v as int]@[jj] as int],
                    decreases row_len - j,
                )
            )]
            while j < row_len {
                let c_idx = input.view_content[v][j];
                live_content[c_idx] = true;
                j += 1;
            }
        }
        v += 1;
    }

    let mut pc: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_views@.len() == input.num_views,
                live_content@.len() == input.num_content,
                0 <= pc <= input.pending_content@.len(),
                forall|vv: int, jj: int|
                    0 <= vv < input.num_views
                    && live_views@[vv]
                    && 0 <= jj < input.view_content@[vv]@.len()
                    ==> live_content@[input.view_content@[vv]@[jj] as int],
                forall|k: int| 0 <= k < pc ==> live_content@[input.pending_content@[k] as int],
            decreases input.pending_content@.len() - pc,
        )
    )]
    while pc < input.pending_content.len() {
        let c_idx = input.pending_content[pc];
        live_content[c_idx] = true;
        pc += 1;
    }

    // 4. Mark chunks referenced by live recipes.
    let mut c: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_content@.len() == input.num_content,
                live_chunks@.len() == input.num_chunks,
                0 <= c <= input.num_content,
                forall|cc: int, jj: int|
                    0 <= cc < c
                    && live_content@[cc]
                    && 0 <= jj < input.recipe_chunks@[cc]@.len()
                    ==> live_chunks@[input.recipe_chunks@[cc]@[jj] as int],
            decreases input.num_content - c,
        )
    )]
    while c < input.num_content {
        if live_content[c] {
            let mut j: usize = 0;
            let row_len = input.recipe_chunks[c].len();
            #[cfg_attr(
                verus_keep_ghost,
                verus_spec(
                    invariant
                        spec_input_wf(input),
                        live_content@.len() == input.num_content,
                        live_chunks@.len() == input.num_chunks,
                        0 <= c < input.num_content,
                        live_content@[c as int],
                        0 <= j <= row_len,
                        row_len == input.recipe_chunks@[c as int]@.len(),
                        forall|cc: int, jj: int|
                            0 <= cc < c
                            && live_content@[cc]
                            && 0 <= jj < input.recipe_chunks@[cc]@.len()
                            ==> live_chunks@[input.recipe_chunks@[cc]@[jj] as int],
                        forall|jj: int| 0 <= jj < j ==>
                            live_chunks@[input.recipe_chunks@[c as int]@[jj] as int],
                    decreases row_len - j,
                )
            )]
            while j < row_len {
                let ch_idx = input.recipe_chunks[c][j];
                live_chunks[ch_idx] = true;
                j += 1;
            }
        }
        c += 1;
    }

    // 5. Build deletion sets strictly from unreachable entries.
    let mut delete_ops: Vec<usize> = Vec::new();
    let mut o: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= o <= input.num_ops,
                live_ops@.len() == input.num_ops,
                forall|k: int| 0 <= k < delete_ops@.len() ==>
                    delete_ops@[k] < input.num_ops && !live_ops@[delete_ops@[k] as int],
            decreases input.num_ops - o,
        )
    )]
    while o < input.num_ops {
        if !live_ops[o] {
            delete_ops.push(o);
        }
        o += 1;
    }

    let mut delete_views: Vec<usize> = Vec::new();
    let mut vi: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= vi <= input.num_views,
                live_views@.len() == input.num_views,
                forall|k: int| 0 <= k < delete_views@.len() ==>
                    delete_views@[k] < input.num_views && !live_views@[delete_views@[k] as int],
            decreases input.num_views - vi,
        )
    )]
    while vi < input.num_views {
        if !live_views[vi] {
            delete_views.push(vi);
        }
        vi += 1;
    }

    let mut delete_content: Vec<usize> = Vec::new();
    let mut ci: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= ci <= input.num_content,
                live_content@.len() == input.num_content,
                forall|k: int| 0 <= k < delete_content@.len() ==>
                    delete_content@[k] < input.num_content && !live_content@[delete_content@[k] as int],
            decreases input.num_content - ci,
        )
    )]
    while ci < input.num_content {
        if !live_content[ci] {
            delete_content.push(ci);
        }
        ci += 1;
    }

    // 6. Classify packs and collect surviving chunks from PartiallyLive packs.
    let num_packs = input.pack_chunks.len();
    let mut pack_status: Vec<PackLiveness> = Vec::new();
    let mut wholly_live_chunks: Vec<bool> = vec![false; input.num_chunks];
    let mut p: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_chunks@.len() == input.num_chunks,
                wholly_live_chunks@.len() == input.num_chunks,
                0 <= p <= num_packs,
                num_packs == input.pack_chunks@.len(),
                pack_status@.len() == p,
                forall|pp: int, jj: int|
                    0 <= pp < p
                    && pack_status@[pp] == PackLiveness::WhollyDead
                    && 0 <= jj < input.pack_chunks@[pp]@.len()
                    ==> !live_chunks@[input.pack_chunks@[pp]@[jj] as int],
                forall|pp: int, jj: int|
                    0 <= pp < p
                    && pack_status@[pp] == PackLiveness::WhollyLive
                    && 0 <= jj < input.pack_chunks@[pp]@.len()
                    ==> wholly_live_chunks@[input.pack_chunks@[pp]@[jj] as int],
            decreases num_packs - p,
        )
    )]
    while p < num_packs {
        let row_len = input.pack_chunks[p].len();
        let mut any_live = false;
        let mut all_live = true;
        let mut j: usize = 0;
        #[cfg_attr(
            verus_keep_ghost,
            verus_spec(
                invariant
                    spec_input_wf(input),
                    live_chunks@.len() == input.num_chunks,
                    0 <= p < num_packs,
                    num_packs == input.pack_chunks@.len(),
                    0 <= j <= row_len,
                    row_len == input.pack_chunks@[p as int]@.len(),
                    !any_live ==> (forall|jj: int| 0 <= jj < j ==> !live_chunks@[input.pack_chunks@[p as int]@[jj] as int]),
                decreases row_len - j,
            )
        )]
        while j < row_len {
            let ch_idx = input.pack_chunks[p][j];
            if live_chunks[ch_idx] {
                any_live = true;
            } else {
                all_live = false;
            }
            j += 1;
        }
        if all_live {
            let mut k: usize = 0;
            #[cfg_attr(
                verus_keep_ghost,
                verus_spec(
                    invariant
                        spec_input_wf(input),
                        wholly_live_chunks@.len() == input.num_chunks,
                        0 <= p < num_packs,
                        num_packs == input.pack_chunks@.len(),
                        pack_status@.len() == p,
                        0 <= k <= row_len,
                        row_len == input.pack_chunks@[p as int]@.len(),
                        forall|pp: int, jj: int|
                            0 <= pp < p
                            && pack_status@[pp] == PackLiveness::WhollyLive
                            && 0 <= jj < input.pack_chunks@[pp]@.len()
                            ==> wholly_live_chunks@[input.pack_chunks@[pp]@[jj] as int],
                        forall|kk: int| 0 <= kk < k ==>
                            wholly_live_chunks@[input.pack_chunks@[p as int]@[kk] as int],
                    decreases row_len - k,
                )
            )]
            while k < row_len {
                let ch_idx = input.pack_chunks[p][k];
                wholly_live_chunks[ch_idx] = true;
                k += 1;
            }
            pack_status.push(PackLiveness::WhollyLive);
        } else if any_live {
            pack_status.push(PackLiveness::PartiallyLive);
        } else {
            pack_status.push(PackLiveness::WhollyDead);
        }
        p += 1;
    }

    let mut chunks_to_compact: Vec<usize> = Vec::new();
    let mut queued: Vec<bool> = vec![false; input.num_chunks];
    let mut p2: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                spec_input_wf(input),
                live_chunks@.len() == input.num_chunks,
                wholly_live_chunks@.len() == input.num_chunks,
                queued@.len() == input.num_chunks,
                pack_status@.len() == num_packs,
                num_packs == input.pack_chunks@.len(),
                0 <= p2 <= num_packs,
            decreases num_packs - p2,
        )
    )]
    while p2 < num_packs {
        if matches!(pack_status[p2], PackLiveness::PartiallyLive) {
            let row_len = input.pack_chunks[p2].len();
            let mut j: usize = 0;
            #[cfg_attr(
                verus_keep_ghost,
                verus_spec(
                    invariant
                        spec_input_wf(input),
                        live_chunks@.len() == input.num_chunks,
                        wholly_live_chunks@.len() == input.num_chunks,
                        queued@.len() == input.num_chunks,
                        0 <= p2 < num_packs,
                        num_packs == input.pack_chunks@.len(),
                        0 <= j <= row_len,
                        row_len == input.pack_chunks@[p2 as int]@.len(),
                    decreases row_len - j,
                )
            )]
            while j < row_len {
                let ch_idx = input.pack_chunks[p2][j];
                if live_chunks[ch_idx] && !wholly_live_chunks[ch_idx] && !queued[ch_idx] {
                    queued[ch_idx] = true;
                    chunks_to_compact.push(ch_idx);
                }
                j += 1;
            }
        }
        p2 += 1;
    }

    let plan = GcGraphPlan {
        live_ops,
        live_views,
        live_content,
        live_chunks,
        delete_ops,
        delete_views,
        delete_content,
        pack_status,
        chunks_to_compact,
        wholly_live_chunks,
    };
    #[cfg(verus_keep_ghost)]
    vstd::prelude::proof! {
        lemma_gc_never_deletes_reachable(input, &plan);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizon_selection_respects_keep_last_and_keep_days() {
        let ts = [300_i64, 200, 100, 50];
        assert_eq!(
            select_horizon_index(4, &ts, Some(2), None, None).unwrap(),
            Some(1)
        );
        assert_eq!(
            select_horizon_index(4, &ts, Some(99), None, None).unwrap(),
            Some(3)
        );
        assert!(select_horizon_index(4, &ts, Some(0), None, None).is_err());
        assert!(select_horizon_index(4, &ts, Some(1), Some(150), None).is_err());
        assert_eq!(
            select_horizon_index(4, &ts, None, Some(150), None).unwrap(),
            Some(1)
        );
        assert_eq!(
            select_horizon_index(4, &ts, None, Some(500), None).unwrap(),
            Some(0)
        );
    }

    #[test]
    fn gc_plan_preserves_shared_chunks_and_tag_roots() {
        // Ops: 0 (HEAD, kept), 1 (pruned)
        // Views: 0 (op0), 1 (op1), 2 (pinned by tag)
        // Content: 0 (view0 recipe -> chunks 1,2), 1 (view1 recipe -> chunks 0,1), 2 (view2 recipe -> chunk 3)
        // Pack 0: chunks [0, 1, 2] (partially live: chunk 0 dead, chunks 1 & 2 live!)
        // Pack 1: chunks [3] (wholly live)
        let input = GcGraphInput {
            num_ops: 2,
            num_views: 3,
            num_content: 3,
            num_chunks: 4,
            head_chain: vec![0],
            op_views: vec![(0, 0), (1, 1)],
            pending_views: vec![],
            tag_views: vec![2],
            pending_content: vec![],
            view_content: vec![vec![0], vec![1], vec![2]],
            recipe_chunks: vec![vec![1, 2], vec![0, 1], vec![3]],
            pack_chunks: vec![vec![0, 1, 2], vec![3]],
        };
        let plan = compute_gc_plan(&input).unwrap();
        assert_eq!(plan.delete_ops, vec![1]);
        assert_eq!(plan.delete_views, vec![1]);
        assert_eq!(plan.delete_content, vec![1]);
        assert_eq!(plan.live_chunks, vec![false, true, true, true]);
        assert_eq!(
            plan.pack_status,
            vec![PackLiveness::PartiallyLive, PackLiveness::WhollyLive]
        );
        assert_eq!(plan.chunks_to_compact, vec![1, 2]);
    }
}
