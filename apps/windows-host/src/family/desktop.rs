//! Identity and capacity policy for roots exposed by the ordinary desktop grant.
use super::{MAX_MEMBERS, Relation};
use anyhow::{Context, Result};
use anyremote_session::WindowRole;
use std::collections::{HashMap, HashSet, hash_map::Entry};

/// The wire catalog has a fixed capacity. Charge complete families to it so
/// an omitted parent cannot leave a selectable popup from a different root.
pub(super) fn fit_families(
    admitted: &mut HashMap<u64, Relation>,
    desktop: &HashMap<u64, u64>,
    mapped: &HashSet<u64>,
    previous: &HashSet<u64>,
) -> Result<()> {
    if admitted.len() <= MAX_MEMBERS {
        return Ok(());
    }
    let mut sizes = HashMap::<u64, usize>::new();
    for relation in admitted.values() {
        *sizes.entry(relation.app_id).or_default() += 1;
    }
    let mut candidates: Vec<_> = desktop
        .iter()
        .filter_map(|(&root, &app)| Some((root, app, *sizes.get(&app)?)))
        .collect();
    let explicit = admitted.len() - candidates.iter().map(|(_, _, size)| size).sum::<usize>();
    let mut remaining = MAX_MEMBERS
        .checked_sub(explicit)
        .with_context(|| format!("authorized APP catalog exceeds {MAX_MEMBERS} windows"))?;
    candidates.sort_unstable_by_key(|(root, _, _)| {
        (!mapped.contains(root), !previous.contains(root), *root)
    });
    let mut omitted = HashSet::new();
    for (_, app, size) in candidates {
        if size <= remaining {
            remaining -= size;
        } else {
            omitted.insert(app);
        }
    }
    admitted.retain(|_, relation| !omitted.contains(&relation.app_id));
    Ok(())
}

pub(super) fn applications(
    previous: &HashMap<u64, u64>,
    observed: &HashSet<u64>,
    eligible: Option<&HashSet<u64>>,
    roots: &mut HashMap<u64, Relation>,
    next_app: &mut u64,
) -> Result<HashMap<u64, u64>> {
    let Some(eligible) = eligible else {
        return Ok(HashMap::new());
    };
    let mut apps = previous.clone();
    apps.retain(|window, _| observed.contains(window) && !roots.contains_key(window));
    for &window in eligible {
        let Entry::Vacant(slot) = roots.entry(window) else {
            continue;
        };
        let app_id = match apps.entry(window) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                *next_app = next_app.checked_add(1).context("APP identity exhausted")?;
                *entry.insert(*next_app)
            }
        };
        slot.insert(Relation {
            app_id,
            parent: None,
            role: WindowRole::Independent,
        });
    }
    Ok(apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_desktop_roots_keep_identity_without_granting_access_or_reusing_a_dead_lifetime() {
        let visible = HashSet::from([7]);
        let empty = HashSet::new();
        let mut next = 1;
        let mut roots = HashMap::new();
        let previous = applications(
            &HashMap::new(),
            &visible,
            Some(&visible),
            &mut roots,
            &mut next,
        )
        .unwrap();
        let app = roots[&7].app_id;
        roots.clear();
        let hidden =
            applications(&previous, &visible, Some(&empty), &mut roots, &mut next).unwrap();
        assert_eq!(hidden[&7], app);
        assert!(roots.is_empty());
        applications(&hidden, &visible, Some(&visible), &mut roots, &mut next).unwrap();
        assert_eq!(roots[&7].app_id, app);
        roots.clear();
        assert!(
            applications(&hidden, &visible, None, &mut roots, &mut next)
                .unwrap()
                .is_empty()
        );
        assert!(roots.is_empty());
        let replacement = HashSet::from([8]);
        let fresh = applications(
            &hidden,
            &replacement,
            Some(&replacement),
            &mut roots,
            &mut next,
        )
        .unwrap();
        assert!(!fresh.contains_key(&7));
        assert!(fresh[&8] > app);
    }

    #[test]
    fn catalog_capacity_keeps_grants_and_mapped_roots_before_other_complete_families() {
        let mut admitted: HashMap<_, _> = (1..=251)
            .map(|id| {
                (
                    id,
                    Relation {
                        app_id: 1,
                        parent: None,
                        role: WindowRole::Independent,
                    },
                )
            })
            .collect();
        let mut desktop = HashMap::new();
        for (root, app, size) in [(300, 2, 2), (400, 3, 2), (500, 4, 2), (600, 5, 1)] {
            desktop.insert(root, app);
            admitted.insert(
                root,
                Relation {
                    app_id: app,
                    parent: None,
                    role: WindowRole::Independent,
                },
            );
            if size > 1 {
                admitted.insert(
                    root + 1,
                    Relation {
                        app_id: app,
                        parent: Some(root),
                        role: WindowRole::Owned,
                    },
                );
            }
        }
        let original = admitted.clone();
        let mapped = HashSet::from([500]);
        let previous = HashSet::from([400]);
        fit_families(&mut admitted, &desktop, &mapped, &previous).unwrap();
        assert_eq!(admitted.len(), MAX_MEMBERS);
        assert!((1..=251).all(|id| admitted.contains_key(&id)));
        assert!(
            [400, 401, 500, 501, 600]
                .iter()
                .all(|id| admitted.contains_key(id))
        );
        assert!(!admitted.contains_key(&300) && !admitted.contains_key(&301));
        let mut repeated = original;
        fit_families(&mut repeated, &desktop, &mapped, &previous).unwrap();
        assert_eq!(repeated, admitted);
    }
}
