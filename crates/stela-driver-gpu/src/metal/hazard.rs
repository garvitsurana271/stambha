//! Implicit hazard tracking at command granularity.
//!
//! Metal orders a command buffer's encoders (and a serial compute encoder's
//! dispatches, and a blit encoder's commands) for every tracked resource,
//! and leaves untracked resources to fences and barriers. On one queue, a
//! global memory barrier between a write and the next access orders both
//! kinds, so fences need no commands of their own. The tracker remembers the
//! last write and the intervening reads. A read barrier makes the write
//! visible to its destination scope; a later reader may need a different
//! scope. A write waits for both the previous write and the intervening
//! reads. Reads never wait for one another.
use super::vulkan::{Access, PipelineStages, command::Barrier};

/// What a command does to memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Use {
    pub stages: PipelineStages,
    pub access: Access,
}

impl Use {
    pub const fn new(stages: PipelineStages, access: Access) -> Self {
        Self { stages, access }
    }

    fn writes(&self) -> bool {
        self.access.intersects(Access::WRITES)
    }
}

/// Everything a render pass may touch: its attachments, vertex input and
/// every graphics shader stage.
pub const RENDER_PASS: Use = Use::new(
    PipelineStages::ALL_GRAPHICS,
    Access::MEMORY_READ.union(Access::MEMORY_WRITE),
);

/// Orders all earlier work before all later work. Command buffers start
/// with it, which orders them after everything submitted before.
pub const FULL: Barrier = Barrier {
    src_stages: PipelineStages::ALL_COMMANDS,
    src_access: Access::MEMORY_WRITE,
    dst_stages: PipelineStages::ALL_COMMANDS,
    dst_access: Access::MEMORY_READ.union(Access::MEMORY_WRITE),
};

/// Publishes queue writes to the CPU after completion. It also covers
/// writes before this segment and those an earlier GPU barrier published
/// only to the device.
pub const HOST_READ: Barrier = Barrier {
    dst_stages: PipelineStages::HOST,
    dst_access: Access::HOST_READ,
    ..FULL
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Hazards {
    write_stages: PipelineStages,
    write_access: Access,
    read_stages: PipelineStages,
    /// Destination of the latest barrier publishing this write to readers.
    read_visibility: Option<Use>,
}

impl Hazards {
    /// The barrier `next` needs, if any; records `next` as pending.
    pub fn access(&mut self, next: Use) -> Option<Barrier> {
        if next.writes() {
            let src_stages = self.write_stages | self.read_stages;
            let src_access = self.write_access;
            // The next barrier can chain through this write. Order every
            // intervening reader too, even one that needed no barrier.
            *self = Self {
                write_stages: next.stages,
                write_access: next.access.intersection(Access::WRITES),
                ..Self::default()
            };
            return (!src_stages.is_empty()).then_some(Barrier {
                src_stages,
                src_access,
                dst_stages: next.stages,
                dst_access: if src_access.is_empty() {
                    Access::EMPTY
                } else {
                    next.access
                },
            });
        }
        if next.access.is_empty() {
            return None;
        }
        self.read_stages |= next.stages;
        if self.write_stages.is_empty()
            || self.read_visibility.is_some_and(|scope| {
                scope.stages.contains(next.stages) && scope.access.contains(next.access)
            })
        {
            return None;
        }
        self.read_visibility = Some(next);
        Some(Barrier {
            src_stages: self.write_stages,
            src_access: self.write_access,
            dst_stages: next.stages,
            dst_access: next.access,
        })
    }

    /// A barrier ordering everything pending before everything after, as
    /// Metal's explicit memory barriers and command-buffer starts require.
    pub fn full(&mut self) -> Option<Barrier> {
        let pending = *self != Self::default();
        *self = Self::default();
        pending.then_some(FULL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPUTE_READ: Use = Use::new(PipelineStages::COMPUTE_SHADER, Access::SHADER_READ);
    const COMPUTE_WRITE: Use = Use::new(
        PipelineStages::COMPUTE_SHADER,
        Access::SHADER_READ.union(Access::SHADER_WRITE),
    );
    const COPY: Use = Use::new(
        PipelineStages::ALL_TRANSFER,
        Access::TRANSFER_READ.union(Access::TRANSFER_WRITE),
    );

    #[test]
    fn read_only_sequences_never_wait() {
        let mut hazards = Hazards::default();
        assert_eq!(hazards.access(COMPUTE_READ), None);
        assert_eq!(hazards.access(COMPUTE_READ), None);
        assert_eq!(hazards.full(), Some(FULL));
        assert_eq!(hazards.full(), None, "nothing pending after a full barrier");
    }

    #[test]
    fn writes_order_later_reads_and_writes() {
        let mut hazards = Hazards::default();
        assert_eq!(
            hazards.access(COMPUTE_WRITE),
            None,
            "the first write has nothing to wait for"
        );
        let barrier = hazards.access(COPY).unwrap();
        assert_eq!(barrier.src_stages, PipelineStages::COMPUTE_SHADER);
        assert_eq!(barrier.src_access, Access::SHADER_WRITE);
        assert_eq!(barrier.dst_stages, PipelineStages::ALL_TRANSFER);
        assert_eq!(barrier.dst_access, COPY.access);
        let barrier = hazards.access(COMPUTE_READ).unwrap();
        assert_eq!(barrier.src_access, Access::TRANSFER_WRITE);
    }

    #[test]
    fn writes_after_reads_need_only_execution_order() {
        let mut hazards = Hazards::default();
        assert_eq!(hazards.access(COMPUTE_READ), None);
        let barrier = hazards.access(COMPUTE_WRITE).unwrap();
        assert_eq!(
            (barrier.src_access, barrier.dst_access),
            (Access::EMPTY, Access::EMPTY)
        );
        assert_eq!(barrier.src_stages, PipelineStages::COMPUTE_SHADER);
    }

    #[test]
    fn read_barriers_cover_their_stages_and_accesses() {
        let indirect_read = Use::new(PipelineStages::DRAW_INDIRECT, Access::INDIRECT_COMMAND_READ);
        let indirect_dispatch = Use::new(
            COMPUTE_READ.stages | indirect_read.stages,
            COMPUTE_READ.access | indirect_read.access,
        );
        let mut hazards = Hazards::default();
        assert_eq!(hazards.access(COPY), None);
        assert!(hazards.access(COMPUTE_READ).is_some());
        assert_eq!(hazards.access(COMPUTE_READ), None);
        assert_eq!(
            hazards.access(indirect_dispatch),
            Some(Barrier {
                src_stages: COPY.stages,
                src_access: Access::TRANSFER_WRITE,
                dst_stages: indirect_dispatch.stages,
                dst_access: indirect_dispatch.access,
            })
        );
        assert_eq!(hazards.access(indirect_read), None);
        assert_eq!(hazards.access(COMPUTE_READ), None);
        let rewrite = hazards.access(COPY).unwrap();
        assert_eq!(rewrite.src_stages, COPY.stages | indirect_dispatch.stages);
        assert_eq!(rewrite.src_access, Access::TRANSFER_WRITE);
    }
}
