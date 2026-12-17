// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The job table grouped by the keys dependency checks look up, so a pass over many
//! dependent jobs scans the table once instead of once per dependent.

use std::cell::OnceCell;
use std::collections::HashMap;

use spur_core::dependency::{check_dependencies, DependencyResult};
use spur_core::job::{Job, JobId};

/// Borrows one read of the job table. Each grouping is built the first time a
/// dependency needs it: most passes check none, or only `after*` on scalar jobs.
pub(super) struct DependencyIndex<'a> {
    jobs: &'a HashMap<JobId, Job>,
    array_tasks: OnceCell<HashMap<JobId, Vec<&'a Job>>>,
    by_name_user: OnceCell<HashMap<(&'a str, &'a str), Vec<&'a Job>>>,
}

impl<'a> DependencyIndex<'a> {
    pub(super) fn new(jobs: &'a HashMap<JobId, Job>) -> Self {
        Self {
            jobs,
            array_tasks: OnceCell::new(),
            by_name_user: OnceCell::new(),
        }
    }

    pub(super) fn check(&self, job: &Job) -> DependencyResult {
        check_dependencies(
            job,
            &|id| self.jobs.get(&id),
            &|id| self.array_tasks(id),
            &|name, user| self.jobs_by_name_user(name, user),
        )
    }

    fn array_tasks(&self, array_job_id: JobId) -> Vec<&'a Job> {
        self.array_tasks
            .get_or_init(|| {
                let mut tasks: HashMap<JobId, Vec<&'a Job>> = HashMap::new();
                for job in self.jobs.values() {
                    if let Some(array) = job.spec.array_job_id {
                        tasks.entry(array).or_default().push(job);
                    }
                }
                tasks
            })
            .get(&array_job_id)
            .cloned()
            .unwrap_or_default()
    }

    fn jobs_by_name_user(&self, name: &str, user: &str) -> Vec<&'a Job> {
        self.by_name_user
            .get_or_init(|| {
                let mut named: HashMap<(&'a str, &'a str), Vec<&'a Job>> = HashMap::new();
                for job in self.jobs.values() {
                    named
                        .entry((job.spec.name.as_str(), job.spec.user.as_str()))
                        .or_default()
                        .push(job);
                }
                named
            })
            .get(&(name, user))
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use spur_core::job::{JobSpec, JobState};

    use super::*;

    fn job(id: JobId, name: &str, user: &str, state: JobState) -> Job {
        let spec = JobSpec {
            name: name.into(),
            user: user.into(),
            ..Default::default()
        };
        let mut job = Job::new(id, spec);
        job.state = state;
        job.start_time = (state != JobState::Pending).then(Utc::now);
        job
    }

    fn task(id: JobId, array: JobId, index: u32, state: JobState) -> Job {
        let mut task = job(id, "array", "alice", state);
        task.spec.array_job_id = Some(array);
        task.spec.array_task_id = Some(index);
        task
    }

    fn scan(job: &Job, jobs: &HashMap<JobId, Job>) -> DependencyResult {
        check_dependencies(
            job,
            &|id| jobs.get(&id).cloned(),
            &|id| {
                jobs.values()
                    .filter(|j| j.spec.array_job_id == Some(id))
                    .cloned()
                    .collect()
            },
            &|name, user| {
                jobs.values()
                    .filter(|j| j.spec.name == name && j.spec.user == user)
                    .cloned()
                    .collect()
            },
        )
    }

    #[test]
    fn matches_a_scan_of_the_job_table() {
        const STATES: [JobState; 7] = [
            JobState::Pending,
            JobState::Running,
            JobState::Completing,
            JobState::Completed,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Timeout,
        ];
        const ARRAYS: JobId = 1000;
        const UNKNOWN: JobId = 9999;

        let mut table: Vec<Job> = Vec::new();
        for (i, state) in STATES.into_iter().enumerate() {
            let id = i as JobId;
            table.push(job(id + 1, &format!("name{}", i % 3), "alice", state));
            table.push(job(id + 11, &format!("name{}", i % 2), "bob", state));
            let array = ARRAYS + id;
            table.push(task(100 + id * 10, array, 0, JobState::Completed));
            table.push(task(101 + id * 10, array, 1, state));
        }
        let jobs: HashMap<JobId, Job> = table.into_iter().map(|j| (j.job_id, j)).collect();

        let scalars = 1..=STATES.len() as JobId;
        let arrays = ARRAYS..ARRAYS + STATES.len() as JobId;
        let mut dependencies = vec!["singleton".to_string()];
        for target in scalars.chain(arrays).chain([UNKNOWN]) {
            for kind in ["after", "afterok", "afterany", "afternotok", "aftercorr"] {
                dependencies.push(format!("{kind}:{target}"));
                dependencies.push(format!("{kind}:{target},singleton"));
            }
        }

        let index = DependencyIndex::new(&jobs);
        let mut seen = [0; 3];
        for dependency in dependencies {
            for (name, user) in [("name0", "alice"), ("name1", "bob"), ("other", "carol")] {
                for task_index in [None, Some(0), Some(1), Some(2)] {
                    let mut dependent = job(500, name, user, JobState::Pending);
                    dependent.spec.dependency = vec![dependency.clone()];
                    dependent.spec.array_task_id = task_index;

                    let expected = scan(&dependent, &jobs);
                    assert_eq!(
                        index.check(&dependent),
                        expected,
                        "{dependency} from {name}/{user} task {task_index:?}"
                    );
                    seen[expected as usize] += 1;
                }
            }
        }
        assert!(seen.iter().all(|&count| count > 0), "outcomes: {seen:?}");
    }

    #[test]
    fn a_singleton_ignores_itself_and_waits_for_its_namesake() {
        let mut first = job(1, "nightly", "alice", JobState::Pending);
        first.spec.dependency = vec!["singleton".into()];
        let alone: HashMap<JobId, Job> = [(1, first.clone())].into();
        assert_eq!(
            DependencyIndex::new(&alone).check(&first),
            DependencyResult::Satisfied
        );

        let mut jobs = alone;
        jobs.insert(2, job(2, "nightly", "alice", JobState::Running));
        assert_eq!(
            DependencyIndex::new(&jobs).check(&first),
            DependencyResult::Waiting
        );
    }
}
