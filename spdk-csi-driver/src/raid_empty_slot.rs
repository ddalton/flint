//! Empty raid1 slots at NodeStage (series patch 0016).
//!
//! NodeStage assembles a volume's raid1 from the legs it can attach. Until 0016 the raid had a
//! slot for each of those and no other, so a leg that returned later had nowhere to go:
//! `bdev_raid_add_base_bdev` fills only an empty slot of an online raid, and hot rejoin
//! refused (`hot_rejoin::raid_has_empty_slot`) until the next stage made the raid again. A
//! 1-of-N stage had no raid at all (SPDK's raid1 needs two slots), only a direct serve.
//!
//! With 0016, `bdev_raid_create` takes `""` for a slot without a superblock, and leaves it
//! empty in the shape a member the online raid lost leaves it: name and uuid null, not
//! configured, not operational, no barrier loss. NodeStage now names one `""` per member of
//! the volume it left out, so the raid has a slot for every member and hot rejoin can add a
//! returning leg live; a 1-of-N stage is a raid `[leg, "", ...]`. A target without 0016
//! refuses `""` in the RPC, before it creates anything ([`is_refusal`]), and the stage then
//! assembles as before, without the empty slots (and a 1-of-N stage serves direct).

/// `disabled` keeps NodeStage from naming empty slots (the assembly before 0016); anything
/// else, or unset, names them wherever the local spdk-tgt takes them.
pub const ENV: &str = "FLINT_RAID_EMPTY_SLOTS";

pub fn enabled() -> bool {
    std::env::var(ENV).map(|v| v != "disabled").unwrap_or(true)
}

/// The empty slots a stage names: one for each member of the volume it did not attach.
pub fn empty_slots(members: usize, attached: usize, enabled: bool) -> usize {
    if enabled {
        members.saturating_sub(attached)
    } else {
        0
    }
}

/// The `base_bdevs` of the create: the attached legs, then `empty` slots named `""`. Nothing
/// maps a slot to a replica by position (members are matched by name or uuid), so the empty
/// slots go last.
pub fn with_empty_slots(attached: &[String], empty: usize) -> Vec<String> {
    let mut slots = attached.to_vec();
    slots.extend(std::iter::repeat_n(String::new(), empty));
    slots
}

/// Is this `bdev_raid_create` error the refusal of a target without 0016? v26.09's RPC refuses
/// an empty base bdev name before it creates the raid; with 0016 it refuses one only with a
/// superblock, which flint never asks for. 0016's own refusals (a level without a minimum of
/// operational members, fewer named than that minimum) do not say this, and are not a target
/// without 0016: they fail the stage.
pub fn is_refusal(msg: &str) -> bool {
    msg.contains("The base bdev name cannot be empty")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_for_every_member_left_out() {
        assert_eq!(empty_slots(3, 1, true), 2);
        assert_eq!(empty_slots(2, 1, true), 1);
        assert_eq!(empty_slots(3, 3, true), 0);
        // admitted standbys or forced-stale legs never make more bases than members, but the
        // count must not wrap if they did
        assert_eq!(empty_slots(2, 3, true), 0);
        assert_eq!(empty_slots(3, 1, false), 0);
    }

    #[test]
    fn empty_slots_follow_the_attached_legs() {
        let legs = vec!["lvs/a".to_string(), "nvme_x_n1".to_string()];
        assert_eq!(with_empty_slots(&legs, 1), vec!["lvs/a", "nvme_x_n1", ""]);
        assert_eq!(with_empty_slots(&legs, 0), legs);
        assert_eq!(with_empty_slots(&legs[..1], 2), vec!["lvs/a", "", ""]);
    }

    #[test]
    fn only_the_unpatched_refusal_falls_back() {
        // v26.09 bdev_raid_rpc.c, through the node agent's error form
        assert!(is_refusal(
            "Failed to create RAID bdev raid_pvc-1: SPDK RPC error: Code=-22 Msg=The base bdev \
             name cannot be empty: Invalid argument"
        ));
        // 0016's own refusals and anything else fail the stage
        assert!(!is_refusal("Code=-22 Msg=Invalid argument"));
        assert!(!is_refusal("Code=-17 Msg=File exists"));
        assert!(!is_refusal(
            "raid bdev raid_x: cannot leave 1 base bdev slot(s) empty: fewer base bdevs named \
             than the raid level needs (0 named, at least 1 needed)"
        ));
    }
}
