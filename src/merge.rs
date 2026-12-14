//! Implementation of `mergiraf merge`

use std::{
    cmp::Ordering,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use itertools::Itertools;
use log::{debug, info, warn};

use crate::{
    DisplaySettings, LangProfile, MergeResult,
    attempts::AttemptsCache,
    line_based::{
        LINE_BASED_METHOD, line_based_merge, line_based_merge_with_duplicate_signature_detection,
    },
    resolve_merge, structured_merge, TextualMergeStrategy,
};

/// Merge the files textually and then attempt to merge any conflicts
/// in a structured way (see [`structured_merge`]).
/// If there are still conflicts and a full merge is requested, a fully structured
/// merge (independently of the textual merge) is attempted
#[allow(clippy::too_many_arguments)]
pub fn line_merge_and_structured_resolution(
    contents_base: &'static str,
    contents_left: &'static str,
    contents_right: &'static str,
    fname_base: &'static Path,
    settings: DisplaySettings<'static>,
    full_merge: bool,
    attempts_cache: Option<&AttemptsCache>,
    debug_dir: Option<&'static Path>,
    timeout: Duration,
    language: Option<&str>,
    print_chunks: bool,
    semistructured: Option<TextualMergeStrategy>,
) -> MergeResult {
    let Ok(lang_profile) = LangProfile::find_by_filename_or_name(fname_base, language) else {
        info!(
            "[FALLBACK] no supported language for {}: only a line-based merge is done",
            fname_base.display()
        );
        return line_based_merge(contents_base, contents_left, contents_right, &settings);
    };

    let merges = cascading_merge(
        contents_base,
        contents_left,
        contents_right,
        lang_profile,
        settings,
        full_merge,
        debug_dir,
        timeout,
        print_chunks,
        semistructured,
    );

    match select_best_merge(merges) {
        LineBasedAndBestAre::TheSame(merge) => merge,
        LineBasedAndBestAre::NotTheSame { line_based, best } => {
            if best.conflict_count == 0 {
                // for successful merges that aren't line-based,
                // give the opportunity to the user to review Mergiraf's work
                if let Some(cache) = attempts_cache {
                    match cache.new_attempt(
                        fname_base,
                        contents_base,
                        contents_left,
                        contents_right,
                    ) {
                        Ok(attempt) => {
                            best.store_in_attempt(&attempt);
                            line_based.store_in_attempt(&attempt);
                            best.mark_as_best_merge_in_attempt(&attempt, line_based.conflict_count);
                        }
                        Err(err) => {
                            warn!("Could not store merging attempt for later review: {err}");
                        }
                    }
                }
            }
            best
        }
    }
}

/// Attempts various merging methods in turn, and stops early when
/// any of them finds a conflict-free merge without any additional issues.
#[allow(clippy::too_many_arguments)]
pub fn cascading_merge(
    contents_base: &'static str,
    contents_left: &'static str,
    contents_right: &'static str,
    lang_profile: &'static LangProfile,
    settings: DisplaySettings<'static>,
    full_merge: bool,
    debug_dir: Option<&'static Path>,
    timeout: Duration,
    print_chunks: bool,
    semistructured: Option<TextualMergeStrategy>,
) -> Vec<MergeResult> {
    // first attempt: try to merge as line-based
    let start = Instant::now();
    let (parsed_conflicts, line_based_merge) = line_based_merge_with_duplicate_signature_detection(
        contents_base,
        contents_left,
        contents_right,
        &settings,
        lang_profile,
        semistructured.is_some(),
    );
    log::info!("[TIME] Phase 1 (line-based merge) took: {:?}", start.elapsed());
    if line_based_merge.conflict_count == 0 && !line_based_merge.has_additional_issues {
        return vec![line_based_merge];
    }
    if line_based_merge.has_additional_issues {
        info!(
            "[MERGE] the line-based merge ({} conflict(s)) introduces duplicate signatures: \
            the structured resolution of its conflicts is skipped and a full structured merge is attempted",
            line_based_merge.conflict_count
        );
    }

    let (tx, rx) = oneshot::channel();

    thread::spawn(move || {
        let mut merges = Vec::new();

        // second attempt: to solve the conflicts from the line-based merge
        if !line_based_merge.has_additional_issues {

            info!("[ATTEMPT] start: structured resolution of the conflicts of the line-based merge");
            let start_phase2 = Instant::now(); 

            let solved_merge = resolve_merge(&parsed_conflicts, &settings, lang_profile, debug_dir, print_chunks, semistructured);

            log::info!("[TIME] Phase 2 (structure on line-based conflicts) took: {:?}", start_phase2.elapsed());

            match solved_merge {
                Ok(recovered_merge) => {
                    info!(
                        "[ATTEMPT] result: structured resolution of the conflicts of the line-based merge: {}",
                        describe_merge(&recovered_merge)
                    );
                    if recovered_merge.conflict_count == 0 && !recovered_merge.has_additional_issues
                    {
                        let _ = tx.send(vec![recovered_merge]);
                        return;
                    }
                    merges.push(recovered_merge);
                }
                Err(err) => {
                    info!(
                        "[FALLBACK] the structured resolution of the conflicts of the line-based merge failed, \
                        so it is discarded: {err}"
                    );
                }
            }
        }

        if full_merge || line_based_merge.has_additional_issues {
            // third attempt: full-blown structured merge

            info!("[ATTEMPT] start: full structured merge of the entire file");
            let start_phase3 = Instant::now();

            let structured_merge = structured_merge(
                contents_base,
                contents_left,
                contents_right,
                None,
                &settings,
                lang_profile,
                debug_dir,
                print_chunks,
                semistructured,
            );

            log::info!("[TIME] Phase 3 (structure on entire file) took: {:?}", start_phase3.elapsed());

            match structured_merge {
                Ok(successful_merge) => {
                    info!(
                        "[ATTEMPT] result: full structured merge of the entire file: {}",
                        describe_merge(&successful_merge)
                    );
                    merges.push(successful_merge);
                }
                Err(parse_error) => {
                    info!(
                        "[FALLBACK] the full structured merge of the entire file failed, \
                        so it is discarded: {parse_error}"
                    );
                }
            };
        }
        let _ = tx.send(merges);
    });

    let mut merges = if timeout.is_zero() {
        rx.recv().unwrap()
    } else {
        match rx.recv_timeout(timeout) {
            Ok(merges) => merges,
            Err(oneshot::RecvTimeoutError::Timeout) => {
                warn!("structured merge took too long, falling back to Git");
                info!(
                    "[FALLBACK] timeout of {timeout:?} exceeded: the structured attempts are abandoned \
                    and only the line-based merge remains"
                );
                vec![]
            }
            Err(oneshot::RecvTimeoutError::Disconnected) => unreachable!(),
        }
    };

    merges.push(line_based_merge);
    merges
}

/// A short description of a merge result, for the logs.
fn describe_merge(merge: &MergeResult) -> String {
    format!(
        "{} conflict(s), conflict mass {}{}",
        merge.conflict_count,
        merge.conflict_mass,
        if merge.has_additional_issues {
            ", with duplicate signatures"
        } else {
            ""
        }
    )
}

enum LineBasedAndBestAre {
    TheSame(MergeResult),
    NotTheSame {
        line_based: MergeResult,
        best: MergeResult,
    },
}

/// Takes a non-empty vector of merge results
/// Returns both the line-based and the best one
/// These may happen to coincide, so returns either one or two merges
fn select_best_merge(mut merges: Vec<MergeResult>) -> LineBasedAndBestAre {
    merges.sort_by_key(|merge| merge.conflict_mass);
    debug!("~~~ Merge statistics ~~~");
    for merge in &merges {
        debug!(
            "{}: {} conflict(s), {} mass, has_additional_issues: {}",
            merge.method, merge.conflict_count, merge.conflict_mass, merge.has_additional_issues
        );
    }

    info!(
        "[RESULT] candidates: {}",
        merges
            .iter()
            .map(|merge| format!("{} ({})", merge.method, describe_merge(merge)))
            .join("; ")
    );

    let best_pos = merges
        .iter()
        .position(|merge| !merge.has_additional_issues)
        .unwrap_or_default();
    let best = &merges[best_pos];
    info!("[RESULT] selected: {} ({})", best.method, describe_merge(best));
    if best.method == LINE_BASED_METHOD && (best.conflict_count > 0 || best.has_additional_issues) {
        info!("[FALLBACK] the line-based merge is used: no structured attempt produced a better result");
    }
    let line_based_pos = merges
        .iter()
        .position(|merge| merge.method == LINE_BASED_METHOD)
        .expect("No line-based merge available");

    match best_pos.cmp(&line_based_pos) {
        Ordering::Equal => {
            let best = merges.swap_remove(best_pos);
            LineBasedAndBestAre::TheSame(best)
        }
        // in the following 2 cases, we remove the merge that comes later in the list first
        // in order to avoid messing up the other one's index
        Ordering::Less => {
            let line_based = merges.swap_remove(line_based_pos);
            let best = merges.swap_remove(best_pos);
            LineBasedAndBestAre::NotTheSame { line_based, best }
        }
        Ordering::Greater => {
            let best = merges.swap_remove(best_pos);
            let line_based = merges.swap_remove(line_based_pos);
            LineBasedAndBestAre::NotTheSame { line_based, best }
        }
    }
}
