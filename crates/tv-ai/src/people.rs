//! Who a face is: the nearest faces already named (Takeout's tagged
//! samples and faces the user confirmed), preferring ones from around the
//! same time (children change a lot), and groups of unknown faces.

use crate::store::FaceRow;
use crate::vec::dot;
use std::collections::HashMap;

/// A guess needs at least this similarity…
pub const MATCH: f32 = 0.38;
/// …and to beat the next person by this much.
pub const MARGIN: f32 = 0.04;
/// Unknown faces this similar are one person.
pub const CLUSTER: f32 = 0.45;
/// Similarity taken off per year between the two photos (at most 10 years).
const PER_YEAR: f32 = 0.006;
const YEAR: f32 = 365.25 * 86_400.0;

/// Faces with names, to match against.
pub struct Known {
    names: Vec<String>,
    rows: Vec<(usize, i64, Vec<f32>)>,
}

impl Known {
    pub fn new(faces: &[FaceRow]) -> Known {
        let mut names: Vec<String> = Vec::new();
        let mut idx: HashMap<String, usize> = HashMap::new();
        let mut rows = Vec::new();
        for f in faces {
            let Some(n) = &f.name else { continue };
            let i = *idx.entry(n.clone()).or_insert_with(|| {
                names.push(n.clone());
                names.len() - 1
            });
            rows.push((i, f.taken, f.v.clone()));
        }
        Known { names, rows }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The best person for a face (name, similarity), or None when no one
    /// is close enough or two people are about as close.
    pub fn best(&self, v: &[f32], taken: i64, rejected: &[String]) -> Option<(String, f32)> {
        let mut per: Vec<f32> = vec![f32::MIN; self.names.len()];
        for (i, t, w) in &self.rows {
            let years = ((taken - t).abs() as f32 / YEAR).min(10.0);
            let s = dot(v, w) - years * PER_YEAR;
            if s > per[*i] {
                per[*i] = s;
            }
        }
        let mut order: Vec<usize> = (0..per.len()).filter(|&i| !rejected.contains(&self.names[i])).collect();
        order.sort_by(|&a, &b| per[b].total_cmp(&per[a]));
        let first = *order.first()?;
        let second = order.get(1).map(|&i| per[i]).unwrap_or(f32::MIN);
        (per[first] >= MATCH && per[first] - second >= MARGIN).then(|| (self.names[first].clone(), per[first]))
    }
}

/// Seed samples that don't look like the rest of that person's samples
/// (a wrong Takeout tag, or the wrong face picked): their ids.
pub fn odd_seeds(faces: &[FaceRow]) -> Vec<i64> {
    let mut by: HashMap<&str, Vec<&FaceRow>> = HashMap::new();
    for f in faces.iter().filter(|f| f.seed) {
        if let Some(n) = &f.name {
            by.entry(n.as_str()).or_default().push(f);
        }
    }
    let mut out = Vec::new();
    for list in by.values() {
        if list.len() < 5 {
            continue;
        }
        for f in list {
            let mut s: Vec<f32> = list.iter().filter(|g| g.id != f.id).map(|g| dot(&f.v, &g.v)).collect();
            s.sort_by(|a, b| b.total_cmp(a));
            // like at least a few of the others
            let k = (s.len() / 4).max(2).min(s.len());
            let typical = s[..k].iter().sum::<f32>() / k as f32;
            if typical < 0.3 {
                out.push(f.id);
            }
        }
    }
    out
}

/// Groups faces that look alike (any chain of pairs at `thresh` or more),
/// biggest first.
pub fn cluster(faces: &[(i64, &[f32])], thresh: f32) -> Vec<Vec<i64>> {
    let n = faces.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn root(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for i in 0..n {
        for j in i + 1..n {
            if dot(faces[i].1, faces[j].1) >= thresh {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                if a != b {
                    parent[a] = b;
                }
            }
        }
    }
    let mut groups: HashMap<usize, Vec<i64>> = HashMap::new();
    for (i, f) in faces.iter().enumerate() {
        let r = root(&mut parent, i);
        groups.entry(r).or_default().push(f.0);
    }
    let mut out: Vec<Vec<i64>> = groups.into_values().collect();
    out.sort_by(|a, b| b.len().cmp(&a.len()).then(a[0].cmp(&b[0])));
    out
}

/// Guesses for every face without a name, and groups for the rest:
/// (id, guess, similarity, group).
pub fn label(faces: &[FaceRow]) -> Vec<crate::store::Label> {
    let known = Known::new(faces);
    let mut out = Vec::new();
    let mut unknown: Vec<(i64, &[f32])> = Vec::new();
    for f in faces.iter().filter(|f| f.name.is_none()) {
        match known.best(&f.v, f.taken, &f.rejected) {
            Some((n, s)) => out.push((f.id, Some(n), Some(s), None)),
            None => unknown.push((f.id, &f.v)),
        }
    }
    for (gi, g) in cluster(&unknown, CLUSTER).into_iter().enumerate() {
        for id in g {
            out.push((id, None, None, Some(gi as i64 + 1)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vec::normalize;

    fn face(id: i64, name: Option<&str>, v: &[f32], taken: i64) -> FaceRow {
        let mut v = v.to_vec();
        normalize(&mut v);
        FaceRow {
            id,
            key: id,
            media: String::new(),
            rect: [0.0; 4],
            score: 0.9,
            v,
            taken,
            name: name.map(String::from),
            guess: None,
            sim: None,
            cluster: None,
            seed: name.is_some(),
            rejected: Vec::new(),
        }
    }

    #[test]
    fn guesses_the_nearest_person_and_groups_the_rest() {
        let faces = vec![
            face(1, Some("Ali"), &[1.0, 0.0, 0.0, 0.0], 0),
            face(2, Some("Sara"), &[0.0, 1.0, 0.0, 0.0], 0),
            face(3, None, &[0.9, 0.1, 0.0, 0.0], 0),
            face(4, None, &[0.0, 0.0, 1.0, 0.1], 0),
            face(5, None, &[0.0, 0.0, 1.0, 0.0], 0),
            face(6, None, &[0.0, 0.0, 0.0, 1.0], 0),
        ];
        let l = label(&faces);
        let get = |id: i64| l.iter().find(|x| x.0 == id).unwrap().clone();
        assert_eq!(get(3).1.as_deref(), Some("Ali"));
        assert_eq!(get(4).3, get(5).3);
        assert_ne!(get(4).3, get(6).3);
        assert!(get(4).1.is_none());
    }

    #[test]
    fn rejected_names_and_close_calls_give_no_guess() {
        let known = Known::new(&[face(1, Some("Ali"), &[1.0, 0.0], 0), face(2, Some("Sara"), &[0.0, 1.0], 0)]);
        let mut v = vec![1.0, 1.0];
        normalize(&mut v);
        assert_eq!(known.best(&v, 0, &[]), None);
        let mut v = vec![1.0, 0.2];
        normalize(&mut v);
        assert_eq!(known.best(&v, 0, &[]).map(|x| x.0), Some("Ali".into()));
        assert_eq!(known.best(&v, 0, &["Ali".into()]), None);
    }

    #[test]
    fn prefers_samples_from_the_same_years() {
        // two samples of Ali: one old, one recent
        let year = 31_557_600i64;
        let known = Known::new(&[face(1, Some("Ali"), &[1.0, 0.3, 0.0], 0), face(2, Some("Omar"), &[1.0, 0.0, 0.3], 10 * year)]);
        let mut v = vec![1.0, 0.15, 0.15];
        normalize(&mut v);
        // equally close in looks: the one from the same time wins
        assert_eq!(known.best(&v, 10 * year, &[]).map(|x| x.0), Some("Omar".into()));
    }

    #[test]
    fn drops_seeds_that_are_someone_else() {
        let mut faces: Vec<FaceRow> = (0..6).map(|i| face(i, Some("Ali"), &[1.0, 0.05 * i as f32, 0.0], 0)).collect();
        faces.push(face(9, Some("Ali"), &[0.0, 0.0, 1.0], 0));
        assert_eq!(odd_seeds(&faces), vec![9]);
    }
}
