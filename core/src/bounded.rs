//! Answers bounded in bytes.
//!
//! `max_items` bounds how many items each list keeps; a caller storing the
//! answer somewhere with a size limit needs the bound in bytes. `max_bytes`
//! finds the largest `max_items` whose answer fits, so every cut is still
//! the one the answer already declares, and says which bound it chose. The
//! command line, the MCP server, the HTTP server and the binding all fit an
//! answer here.

use serde::Serialize;

/// What `max_bytes` chose, carried in the answer as `fitted_to_bytes`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Fitted {
    /// The bound asked for, in bytes of the answer as written.
    pub limit: u64,
    /// The `max_items` that answer was cut with.
    pub max_items: usize,
}

/// The output of the largest answer, by items kept, whose bytes fit `limit`.
///
/// `render(max_items, fitted)` writes the answer cut to `max_items` — `None`
/// for what was asked — declaring `fitted` in it when given. The answer as
/// asked is returned untouched when it fits. Otherwise the bound doubles from
/// one until it no longer fits, then halves the gap, so every answer rendered
/// stays near the limit, however long the lists of the uncut one. `Err(None)`
/// when even an answer with every list empty is larger.
pub fn largest_within<E>(
    limit: Option<u64>,
    asked: Option<usize>,
    mut render: impl FnMut(Option<usize>, Option<Fitted>) -> Result<Vec<u8>, E>,
) -> Result<Vec<u8>, Option<E>> {
    let whole = render(asked, None).map_err(Some)?;
    let Some(limit) = limit else { return Ok(whole) };
    if whole.len() as u64 <= limit {
        return Ok(whole);
    }
    let mut probe = |max_items: usize| -> Result<Option<Vec<u8>>, E> {
        let out = render(Some(max_items), Some(Fitted { limit, max_items }))?;
        Ok((out.len() as u64 <= limit).then_some(out))
    };
    let mut best = probe(0).map_err(Some)?.ok_or(None)?;
    // `fits` always fits and `over` never does: the answer as asked is over.
    let ceiling = asked.unwrap_or(usize::MAX);
    let (mut fits, mut over) = (0usize, ceiling);
    let mut step = 1usize;
    while step < over {
        match probe(step).map_err(Some)? {
            Some(out) => (best, fits) = (out, step),
            None => {
                over = step;
                break;
            }
        }
        step = step.saturating_mul(2);
    }
    while over - fits > 1 {
        let middle = fits + (over - fits) / 2;
        match probe(middle).map_err(Some)? {
            Some(out) => (best, fits) = (out, middle),
            None => over = middle,
        }
    }
    Ok(best)
}

/// `answer` with what `max_bytes` chose beside its fields, as
/// `fitted_to_bytes`; untouched when nothing was fitted or it is no object.
pub fn declare_the_fit(answer: &mut serde_json::Value, fit: Option<Fitted>) {
    if let (Some(fit), Some(fields)) = (fit, answer.as_object_mut()) {
        fields.insert("fitted_to_bytes".to_string(), serde_json::json!(fit));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The largest bound that fits is found, and an answer that fits as
    /// asked is not touched.
    #[test]
    fn the_largest_answer_that_fits_is_chosen() {
        // An answer of 10 bytes per item kept, out of 100 items, plus 5.
        let render = |max: Option<usize>, _: Option<Fitted>| -> Result<Vec<u8>, ()> {
            Ok(vec![b'x'; 5 + 10 * max.unwrap_or(100).min(100)])
        };
        assert_eq!(
            largest_within(Some(2000), None, render).unwrap().len(),
            1005
        );
        assert_eq!(largest_within(Some(400), None, render).unwrap().len(), 395);
        assert_eq!(
            largest_within(Some(400), Some(20), render).unwrap().len(),
            205
        );
        assert!(matches!(largest_within(Some(4), None, render), Err(None)));
    }
}
