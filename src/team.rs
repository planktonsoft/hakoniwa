//! Who does what on a stage: its pool, who takes the next ticket, and who fills its review
//! slots. It takes values and returns values: `App` looks up the agents and what they are
//! doing.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// An agent as `hakoniwa.toml` describes it.
pub struct Member<'a> {
    pub id: &'a str,
    pub name: &'a str,
    /// Its `role` and `roles` in the config, whatever label an event gave it since.
    pub roles: Vec<&'a str>,
    /// Whether it can run anything.
    pub has_harness: bool,
}

/// An agent of a pool, when the next ticket is given out.
#[derive(Clone, Copy, Debug)]
pub struct Worker {
    /// Its place in the team.
    pub agent: usize,
    /// Whether it is on a ticket now: working it, or on a fix or nit round.
    pub on_ticket: bool,
    /// How many of the pipeline's runs it has that haven't ended, reviews included.
    pub load: usize,
}

/// A place among a stage's reviewers for an agent Hakoniwa picks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSlot {
    /// The id, name or role of who may fill it.
    pub role: String,
    /// What its reviewer is asked to look at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// A review slot and the agent who fills it for a piece of work, as `pipeline.json` keeps them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assigned {
    /// The slot as the config had it when it was filled.
    #[serde(flatten)]
    pub slot: ReviewSlot,
    /// The agent's id.
    pub agent: String,
}

/// A role as roles are compared: ASCII case, spaces around it and a leading `/` make no
/// difference.
pub fn role_key(role: &str) -> String {
    role.trim().trim_start_matches('/').to_ascii_lowercase()
}

/// Who one entry of a pool leads to, as places in `team`: the agent with that id or name,
/// harness or not, or else every agent that has it as a role and has a harness, in the
/// team's order. An id or name is the same in any ASCII case, and the first agent in the team
/// wins when several match. A role is the same in any ASCII case, with or without spaces
/// around it or a leading `/`.
pub fn led_to(entry: &str, team: &[Member]) -> Vec<usize> {
    let called = |m: &Member| [m.id, m.name].iter().any(|n| n.eq_ignore_ascii_case(entry));
    if let Some(agent) = team.iter().position(called) {
        return vec![agent];
    }
    let role = role_key(entry);
    let has_role = |m: &Member| m.has_harness && m.roles.iter().any(|r| role_key(r) == role);
    let agents = team.iter().enumerate();
    agents
        .filter(|(_, m)| has_role(m))
        .map(|(i, _)| i)
        .collect()
}

/// The agents of a pool, as places in `team`: those its entries lead to, in the order of the
/// entries, each agent once. An entry is an agent's id or name, in any ASCII case (the first
/// agent in the team wins), or else a role, which leads to all who have it and a harness, in
/// the team's order; ASCII case, spaces around a role and a leading `/` make no difference.
/// An entry that leads to nobody, or names an agent without a harness, is an error.
pub fn expand(entries: &[String], team: &[Member]) -> Result<Vec<usize>, String> {
    let mut pool = Vec::new();
    for entry in entries {
        for agent in able(entry, team)? {
            if !pool.contains(&agent) {
                pool.push(agent);
            }
        }
    }
    Ok(pool)
}

/// Who an entry leads to, or why they can't work for the pool.
fn able(entry: &str, team: &[Member]) -> Result<Vec<usize>, String> {
    let agents = led_to(entry, team);
    if agents.is_empty() {
        return Err(format!(
            "'{entry}' in its role list is no agent, nor a role of one with a harness"
        ));
    }
    if agents.iter().any(|&i| !team[i].has_harness) {
        return Err(format!(
            "'{entry}' in its role list has no harness to run it"
        ));
    }
    Ok(agents)
}

/// Who takes the next ticket: of the pool's agents that aren't on one, the one with the
/// least load, and the first in the pool on a tie.
pub fn next_worker(pool: &[Worker]) -> Option<usize> {
    let free = pool.iter().filter(|w| !w.on_ticket);
    free.min_by_key(|w| w.load).map(|w| w.agent)
}

/// Who fills a stage's review slots for one piece of work: for each role in `slots`, a place
/// in `team`. An agent may fill a slot when the slot leads to them (an id, name or role, as in
/// a pool: see [`led_to`]), they have a harness, and they aren't `taken`: the work's author or
/// a fixed reviewer. Nobody fills two slots. The slots are filled in order. Each goes to the
/// agent with the least `load`, the first in the team on a tie, of those who leave enough
/// agents to fill every slot after it. `Err` is the role of the first slot that can't be
/// filled together with those before it, which `load` never changes.
pub fn fill_slots<'a>(
    slots: &[&'a str],
    team: &[Member],
    taken: &[usize],
    load: impl Fn(usize) -> usize,
) -> Result<Vec<usize>, &'a str> {
    let may_fill = |role: &&str| {
        let mut agents = led_to(role, team);
        agents.retain(|i| team[*i].has_harness && !taken.contains(i));
        agents.sort_by_key(|&i| load(i));
        agents
    };
    let able: Vec<Vec<usize>> = slots.iter().map(may_fill).collect();
    if let Some(empty) = first_unfilled(&able, &[]) {
        return Err(slots[empty]);
    }
    let mut filled = Vec::new();
    for (i, agents) in able.iter().enumerate() {
        let leaves_the_rest = |agent: &&usize| {
            let used = [&filled[..], &[**agent]].concat();
            !filled.contains(*agent) && first_unfilled(&able[i + 1..], &used).is_none()
        };
        let agent = agents.iter().find(leaves_the_rest);
        filled.push(*agent.ok_or(slots[i])?);
    }
    Ok(filled)
}

/// Who fills the slots of a piece of work already under review, in its next round: for each of
/// `slots`, a place in `team`. A slot keeps its agent while they are in the team, have a
/// harness and aren't `taken`, whatever roles they have now. The other slots are filled again
/// as [`fill_slots`] does, by none of the agents kept. `Err` is the role of a slot that nobody
/// is left for.
pub fn refill_slots(
    slots: &[Assigned],
    team: &[Member],
    taken: &[usize],
    load: impl Fn(usize) -> usize,
) -> Result<Vec<usize>, String> {
    let still_reviews = |slot: &Assigned| {
        let agent = team.iter().position(|m| m.id == slot.agent)?;
        (team[agent].has_harness && !taken.contains(&agent)).then_some(agent)
    };
    let kept: Vec<Option<usize>> = slots.iter().map(still_reviews).collect();
    let open = slots.iter().zip(&kept).filter(|(_, agent)| agent.is_none());
    let open: Vec<&str> = open.map(|(a, _)| a.slot.role.as_str()).collect();
    let taken: Vec<usize> = taken.iter().chain(kept.iter().flatten()).copied().collect();
    let mut again = fill_slots(&open, team, &taken, load)?.into_iter();
    Ok(kept
        .into_iter()
        .filter_map(|k| k.or_else(|| again.next()))
        .collect())
}

/// The first slot that can't have an agent of its own together with those before it, when
/// the agents in `used` are out. `able` has the agents who may fill each slot. It is bipartite
/// matching by augmenting paths, as trying every combination can take factorial time.
fn first_unfilled(able: &[Vec<usize>], used: &[usize]) -> Option<usize> {
    let mut holds = HashMap::new();
    (0..able.len()).find(|&slot| {
        let mut asked = used.iter().copied().collect();
        !seat(slot, able, &mut asked, &mut holds)
    })
}

/// Gives `slot` an agent not `asked` yet, moving whoever `holds` another slot out of it when
/// that slot can get someone else. Says whether it could.
fn seat(
    slot: usize,
    able: &[Vec<usize>],
    asked: &mut HashSet<usize>,
    holds: &mut HashMap<usize, usize>,
) -> bool {
    able[slot].iter().any(|&agent| {
        let free = asked.insert(agent)
            && (holds.get(&agent).copied()).is_none_or(|other| seat(other, able, asked, holds));
        if free {
            holds.insert(agent, slot);
        }
        free
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small seeded generator (xorshift), so the laws need no new dependency.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        /// Up to `most` of `words`, some perhaps twice.
        fn some<'a>(&mut self, words: &[&'a str], most: usize) -> Vec<&'a str> {
            let count = self.below(most + 1);
            (0..count).map(|_| words[self.below(words.len())]).collect()
        }
    }

    const NAMES: [&str; 5] = ["mina", "kai", "ren", "tara", "sam"];
    /// `kai` is an agent's id too.
    const ROLES: [&str; 7] = ["dev", "/dev", " Dev ", "QA", "/qa", "security", "kai"];

    fn random_team(random: &mut Random) -> Vec<Member<'static>> {
        let size = 1 + random.below(NAMES.len());
        let member = |&id: &&'static str| Member {
            id,
            // Perhaps another agent's id or name too: the first in the team wins.
            name: NAMES[random.below(NAMES.len())],
            roles: random.some(&ROLES, 3),
            has_harness: random.below(4) > 0,
        };
        NAMES[..size].iter().map(member).collect()
    }

    /// Who `entry` should lead to, worked out from the agents' fields alone: the law's
    /// oracle, so it must not call the code under test.
    fn should_lead_to(entry: &str, team: &[Member]) -> Vec<usize> {
        let lower = entry.to_lowercase();
        let bare = |role: &str| role.to_lowercase().replace(['/', ' '], "");
        let mut by_role = Vec::new();
        for (i, member) in team.iter().enumerate() {
            if member.id == lower || member.name == lower {
                return vec![i];
            }
            if member.has_harness && member.roles.iter().any(|r| bare(r) == bare(entry)) {
                by_role.push(i);
            }
        }
        by_role
    }

    fn entries(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn dev(id: &'static str, roles: &[&'static str]) -> Member<'static> {
        Member {
            id,
            name: id,
            roles: roles.to_vec(),
            has_harness: true,
        }
    }

    #[test]
    fn a_role_is_the_same_with_or_without_its_slash_on_either_side() {
        let team = [
            dev("mina", &["/qa"]),
            dev("kai", &["dev"]),
            dev("ren", &["QA"]),
            dev("tara", &["dev", "/Qa"]),
        ];
        for entry in ["qa", "/qa", "Qa"] {
            assert_eq!(expand(&entries(&[entry]), &team), Ok(vec![0, 2, 3]));
        }
    }

    #[test]
    fn a_role_leaves_out_those_without_a_harness() {
        let mut team = [
            dev("mina", &["dev"]),
            dev("kai", &["dev"]),
            dev("ren", &["qa", "dev"]),
        ];
        team[0].has_harness = false;
        assert_eq!(expand(&entries(&["dev"]), &team), Ok(vec![1, 2]));
    }

    #[test]
    fn an_id_or_name_wins_over_a_role() {
        let mut team = [dev("mina", &["kai"]), dev("kai", &["dev"])];
        assert_eq!(expand(&entries(&["Kai"]), &team), Ok(vec![1]));
        team[1].id = "k";
        assert_eq!(expand(&entries(&["Kai"]), &team), Ok(vec![1]), "by name");
        // Also when it can't run: the role isn't tried instead.
        team[1].has_harness = false;
        assert!(expand(&entries(&["Kai"]), &team).is_err());
    }

    #[test]
    fn law_a_pool_has_each_agent_its_entries_lead_to_once_and_only_those_with_a_harness() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let (mut pools, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let team = random_team(&mut random);
            let words = [&NAMES[..], &ROLES[..], &["KAI", "nobody"]].concat();
            let list = entries(&random.some(&words, 4));
            let leads = |entry: &String| should_lead_to(entry, &team);
            let good = |entry: &String| {
                let agents = leads(entry);
                !agents.is_empty() && agents.iter().all(|&i| team[i].has_harness)
            };
            match expand(&list, &team) {
                Ok(pool) => {
                    pools += 1;
                    assert!(list.iter().all(good), "{list:?}");
                    // By the first entry that leads to them, then in the team's order.
                    let first_entry = |i: usize| list.iter().position(|e| leads(e).contains(&i));
                    let mut wanted: Vec<usize> = (0..team.len())
                        .filter(|&i| first_entry(i).is_some())
                        .collect();
                    wanted.sort_by_key(|&i| first_entry(i));
                    assert_eq!(pool, wanted, "{list:?}");
                }
                Err(why) => {
                    refused += 1;
                    let bad = list.iter().find(|e| !good(e)).expect("a bad entry");
                    assert!(why.contains(&format!("'{bad}'")), "{why}");
                }
            }
        }
        assert!(pools > 1000 && refused > 1000, "{pools} {refused}");
    }

    #[test]
    fn law_the_next_worker_has_the_least_load_of_those_free_and_is_the_first_of_them() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        let mut picked = 0;
        for _ in 0..20_000 {
            let size = random.below(6);
            let pool: Vec<Worker> = (0..size)
                .map(|i| Worker {
                    // Not in the team's order, which must not matter.
                    agent: size - i,
                    on_ticket: random.below(3) == 0,
                    load: random.below(3),
                })
                .collect();
            let Some(agent) = next_worker(&pool) else {
                assert!(pool.iter().all(|w| w.on_ticket), "{pool:?}");
                continue;
            };
            picked += 1;
            let at = pool.iter().position(|w| w.agent == agent).unwrap();
            let taker = pool[at];
            assert!(!taker.on_ticket, "{pool:?}");
            for (i, other) in pool.iter().enumerate().filter(|(_, w)| !w.on_ticket) {
                assert!(taker.load <= other.load, "{pool:?}");
                assert!(i >= at || taker.load < other.load, "{pool:?}");
            }
        }
        assert!(picked > 1000);
    }

    /// The rule for review slots, word for word: go through them in order; for each, try the
    /// agents who may fill it, least load first, then in the team's order; when a later slot
    /// can't be filled, go back and try the next agent. Slow, and the oracle for the law, so
    /// it must not call the code under test.
    fn fill_by_trying_all(
        slots: &[&str],
        team: &[Member],
        taken: &[usize],
        load: &[usize],
    ) -> Option<Vec<usize>> {
        let Some((slot, later)) = slots.split_first() else {
            return Some(Vec::new());
        };
        let mut agents = should_lead_to(slot, team);
        agents.retain(|i| team[*i].has_harness && !taken.contains(i));
        agents.sort_by_key(|&i| (load[i], i));
        agents.into_iter().find_map(|agent| {
            let taken = [taken, &[agent]].concat();
            let rest = fill_by_trying_all(later, team, &taken, load)?;
            Some([vec![agent], rest].concat())
        })
    }

    #[test]
    fn a_slot_goes_to_someone_busier_when_a_later_one_needs_the_idle_agent() {
        let team = [dev("tara", &["qa", "security"]), dev("sam", &["qa"])];
        let slots = ["qa", "security"];
        let tara_has_less_to_do = |i: usize| i;
        assert_eq!(
            fill_slots(&slots, &team, &[], tara_has_less_to_do),
            Ok(vec![1, 0])
        );
    }

    #[test]
    fn a_slot_finds_a_role_with_or_without_its_slash() {
        let team = [dev("mina", &["dev"]), dev("kai", &["/dev"])];
        // Two slots alike need both agents, so each spelling has to find the other one too.
        for slot in ["dev", "/Dev"] {
            let slots = [slot, slot];
            let filled = fill_slots(&slots, &team, &[], |_| 0);
            assert_eq!(filled, Ok(vec![0, 1]), "{slot}");
        }
    }

    #[test]
    fn many_slots_with_too_few_agents_are_refused_at_once() {
        let mut team: Vec<Member> = (0..9).map(|_| dev("tester", &["qa"])).collect();
        team.extend((0..5).map(|_| dev("guard", &["security"])));
        let mut slots = vec!["qa"; 10];
        slots.push("security");
        // Trying every combination would take minutes, wherever the other role's slot is.
        let start = std::time::Instant::now();
        assert_eq!(fill_slots(&slots, &team, &[], |_| 0), Err("qa"));
        slots.rotate_right(1);
        assert_eq!(fill_slots(&slots, &team, &[], |_| 0), Err("qa"));
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }

    #[test]
    fn law_slots_get_the_agents_that_trying_every_combination_finds() {
        let mut random = Random(0xd1b5_4a32_d192_ed03);
        let (mut filled, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let team = random_team(&mut random);
            let words = [&NAMES[..], &ROLES[..], &ROLES[..]].concat();
            let slots = random.some(&words, 4);
            let taken: Vec<usize> = (0..team.len()).filter(|_| random.below(4) == 0).collect();
            let load: Vec<usize> = team.iter().map(|_| random.below(3)).collect();
            let got = fill_slots(&slots, &team, &taken, |i| load[i]);
            let wanted = fill_by_trying_all(&slots, &team, &taken, &load);
            assert_eq!(got.clone().ok(), wanted, "{slots:?} {taken:?} {load:?}");
            let idle = fill_slots(&slots, &team, &taken, |_| 0);
            assert_eq!(got.is_ok(), idle.is_ok(), "load decides only who");
            match got {
                Ok(agents) => {
                    filled += 1;
                    assert_eq!(agents.len(), slots.len());
                    for (i, agent) in agents.iter().enumerate() {
                        assert!(!taken.contains(agent) && !agents[..i].contains(agent));
                    }
                }
                Err(role) => {
                    refused += 1;
                    // The role is that of the first slot that can't join those before it.
                    let fits = |n: &usize| {
                        fill_by_trying_all(&slots[..*n], &team, &taken, &load).is_some()
                    };
                    let most = (0..slots.len()).rev().find(fits).unwrap();
                    assert_eq!(role, slots[most], "{slots:?}");
                }
            }
        }
        assert!(filled > 1000 && refused > 1000, "{filled} {refused}");
    }

    #[test]
    fn law_filling_again_changes_only_the_slots_whose_agent_cant_review() {
        let mut random = Random(0x1f83_d9ab_fb41_bd6b);
        let (mut kept, mut replaced, mut refused) = (0, 0, 0);
        for _ in 0..20_000 {
            let team = random_team(&mut random);
            let taken: Vec<usize> = (0..team.len()).filter(|_| random.below(4) == 0).collect();
            let load: Vec<usize> = team.iter().map(|_| random.below(3)).collect();
            // Nobody holds two saved slots. A saved agent may be gone, or have another role now.
            let mut ids = [&NAMES[..], &["gone"]].concat();
            let roles = random.some(&[&NAMES[..], &ROLES[..], &ROLES[..]].concat(), 4);
            let slots: Vec<Assigned> = roles
                .into_iter()
                .map(|role| Assigned {
                    slot: ReviewSlot {
                        role: role.into(),
                        prompt: None,
                    },
                    agent: ids.swap_remove(random.below(ids.len())).into(),
                })
                .collect();
            let may_stay = |slot: &Assigned| {
                let mut agents = (0..team.len()).filter(|i| !taken.contains(i));
                agents.find(|&i| team[i].id == slot.agent && team[i].has_harness)
            };
            let stay: Vec<usize> = slots.iter().filter_map(may_stay).collect();
            let open = slots.iter().filter(|s| may_stay(s).is_none());
            let open: Vec<&str> = open.map(|s| s.slot.role.as_str()).collect();
            let out = [&taken[..], &stay[..]].concat();
            let wanted = fill_by_trying_all(&open, &team, &out, &load);

            let got = refill_slots(&slots, &team, &taken, |i| load[i]);
            let Ok(agents) = got else {
                refused += 1;
                assert_eq!(wanted, None, "{slots:?} {taken:?}");
                assert!(
                    open.contains(&got.unwrap_err().as_str()),
                    "{slots:?} {taken:?}"
                );
                continue;
            };
            assert_eq!(agents.len(), slots.len());
            let mut again = Vec::new();
            for (i, (slot, agent)) in slots.iter().zip(&agents).enumerate() {
                assert!(!taken.contains(agent) && !agents[..i].contains(agent));
                match may_stay(slot) {
                    Some(saved) => assert_eq!(*agent, saved, "{slots:?} {taken:?}"),
                    None => again.push(*agent),
                }
            }
            kept += stay.len();
            replaced += again.len();
            assert_eq!(Some(again), wanted, "{slots:?} {taken:?} {load:?}");
        }
        assert!(
            kept > 1000 && replaced > 1000 && refused > 1000,
            "{kept} {replaced} {refused}"
        );
    }
}
