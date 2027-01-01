/**
 * The deployment's background jobs on every replica, for the Health screen
 * (docs/plan-host-jobs.md C9). It leads with what does not work, what has
 * stopped because of it and what to do; every job is one table a replica.
 */

import { when } from './runtimeParts';
import './usage.css';

type State = 'running' | 'waiting' | 'standby' | 'retrying' | 'quarantined' | 'stopped';

/** One job on one replica, as `/health/deep` answers it (ordo-host, supervisor.rs and job_words.rs). */
export interface Job {
  job: string;
  state: State;
  owed?: boolean;
  failed_in_a_row?: number;
  last_success_secs?: number;
  last_failure_secs?: number;
  last_error?: string;
  next_try_secs?: number;
  settles_at_secs?: number;
  /** How many tenants its work fails for, and the one it has failed for the longest. */
  tenants?: number;
  tenant_error?: string;
  does?: string;
  while_down?: string;
}

interface Replica {
  node: string;
  seen_secs_ago: number;
  jobs: { leader?: boolean; all?: Job[] } | null;
}

/** The parts of `/health/deep` this section reads. */
export interface JobsHealth {
  space?: string;
  /** Null when the replicas could not be read. */
  replicas?: Replica[] | null;
  /** By job, as the replica that answered runs it. */
  workers?: Record<string, { enabled?: boolean; quarantined?: boolean; reason?: string }> | null;
  supervisor?: { dead_letters?: { total: number; recent: { listener: string; at: number; reason: string }[] } } | null;
}

const STATE_NAME: Record<State, string> = {
  running: 'Running now',
  waiting: 'Waiting for its next run',
  standby: 'Runs on the leader',
  retrying: 'Failed, trying again',
  quarantined: 'Keeps failing',
  stopped: 'Stopped',
};

const count = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
/** Health counts the deployment as degraded for these, and not for 1 failure. */
const keepsFailing = (j: Job) => j.state === 'quarantined' || j.state === 'stopped' || (j.tenants ?? 0) > 0;
const allOf = (r: Replica) => r.jobs?.all ?? [];
/** Whether it says how its jobs do. One that does not is never counted as well. */
const reports = (r: Replica) => allOf(r).length > 0;

function pill(j: Job): string {
  if (keepsFailing(j)) return 'pill pill-held';
  return j.state === 'running' || j.state === 'waiting' ? 'pill pill-ready' : 'pill';
}

const stateName = (j: Job) =>
  keepsFailing(j) && j.state !== 'quarantined' && j.state !== 'stopped'
    ? `Fails for ${count(j.tenants ?? 0, 'tenant')}`
    : STATE_NAME[j.state];

/** What a job that keeps failing needs from the person reading. */
function toDo(j: Job): string {
  if (j.state === 'stopped') {
    return 'Fix the cause, then restart this replica. It does not try again by itself, because ORDO_WORKER_RETRY_MAX_SECS is 0.';
  }
  const next = j.next_try_secs ? ` Next try: ${when(j.next_try_secs)}.` : '';
  return `Fix the cause. The job tries again by itself, so nothing has to be restarted.${next}`;
}

function Trouble(props: { node: string; job: Job }) {
  const { node, job: j } = props;
  const tenantsOnly = j.state !== 'quarantined' && j.state !== 'stopped';
  const tries = j.failed_in_a_row ?? 0;
  return (
    <li className="note">
      <p className="state">
        <span className={pill(j)}>{stateName(j)}</span>
        <strong>
          {j.does ?? j.job} ({j.job}), on {node}
        </strong>
      </p>
      <dl className="facts">
        {j.while_down && (
          <>
            <dt>What has stopped</dt>
            <dd>
              {tenantsOnly && `For ${count(j.tenants ?? 0, 'tenant')} only: `}
              {j.while_down}
            </dd>
          </>
        )}
        <dt>Cause</dt>
        <dd>{(tenantsOnly ? j.tenant_error : j.last_error) ?? 'It gave none.'}</dd>
        <dt>Last worked</dt>
        <dd>{j.last_success_secs ? when(j.last_success_secs) : 'Not since this replica started'}</dd>
        {tries > 0 && (
          <>
            <dt>Failed</dt>
            <dd>{count(tries, 'time')} in a row</dd>
          </>
        )}
        <dt>What to do</dt>
        <dd>{toDo(j)}</dd>
      </dl>
    </li>
  );
}

function Row({ job: j }: { job: Job }) {
  return (
    <tr>
      <th scope="row">
        <span className="usage-name">{j.does ?? j.job}</span>
        {j.does && <span className="mono small">{j.job}</span>}
      </th>
      <td data-label="State">
        <span className={pill(j)}>{stateName(j)}</span>
        {j.owed && <span className="small jobs-more">A run that was due is still to be done.</span>}
        {!keepsFailing(j) && j.settles_at_secs && (
          <span className="small jobs-more">
            Works again. Health counts it as failing until {when(j.settles_at_secs)}.
          </span>
        )}
      </td>
      <td data-label="Last worked">{j.last_success_secs ? when(j.last_success_secs) : 'Not yet'}</td>
      <td data-label="Last failed">
        {j.last_failure_secs ? when(j.last_failure_secs) : 'Never'}
        {j.last_error && <span className="small jobs-more">{j.last_error}</span>}
      </td>
      <td data-label="Failures in a row">{j.failed_in_a_row ?? 0}</td>
    </tr>
  );
}

function ReplicaJobs({ replica: r }: { replica: Replica }) {
  const jobs = allOf(r);
  const bad = jobs.filter(keepsFailing).length;
  const words = reports(r) ? `${count(jobs.length, 'job')}, ${bad === 0 ? 'none keeps failing' : `${bad} failing`}` : 'not reporting its jobs';
  return (
    <details className="logs" open={bad > 0}>
      <summary>
        {r.node}
        {r.jobs?.leader && ' (the leader)'}: {words}
      </summary>
      <p className="muted small">Heard from {count(r.seen_secs_ago, 'second')} ago.</p>
      {jobs.length > 0 && (
        <div className="usage-table" role="region" aria-label={`Jobs on ${r.node}`} tabIndex={0}>
          <table>
            <thead>
              <tr>
                <th scope="col">Job</th>
                <th scope="col">State</th>
                <th scope="col">Last worked</th>
                <th scope="col">Last failed</th>
                <th scope="col">Failures in a row</th>
              </tr>
            </thead>
            <tbody>
              {jobs.map((j) => (
                <Row key={j.job} job={j} />
              ))}
            </tbody>
          </table>
        </div>
      )}
    </details>
  );
}

/** Runs of the deployment's own routines that were given up on. */
function GivenUp(props: { health: JobsHealth }) {
  const dead = props.health.supervisor?.dead_letters;
  const last = dead?.recent[0];
  if (!dead || dead.total === 0) return null;
  return (
    <p className="note">
      {count(dead.total, 'routine run')} in the deployment's own space {dead.total === 1 ? 'was' : 'were'} given up on.
      {last && ` The last one, ${last.listener}, at ${when(last.at)}: ${last.reason}.`} Fix the cause, then run them again
      with <span className="mono">ordo triggers replay --space {props.health.space ?? '<space>'} --routine &lt;name&gt;</span>.
      A tenant's own are not counted here.
    </p>
  );
}

export function Jobs(props: { health: JobsHealth }) {
  const { replicas, workers } = props.health;
  // A door that did not answer: the lines above say so.
  if (replicas === undefined) return null;
  const all = replicas ?? [];
  const bad = all.flatMap((r) => allOf(r).filter(keepsFailing).map((job) => ({ node: r.node, job })));
  const again = all.flatMap(allOf).filter((j) => j.state === 'retrying' && !keepsFailing(j)).length;
  const settling = all.flatMap(allOf).filter((j) => j.settles_at_secs && !keepsFailing(j)).length;
  const told = all.filter(reports).length;
  const silent = all.length - told;
  const off = Object.entries(workers ?? {}).filter(([, w]) => w.enabled === false && !w.quarantined);
  return (
    <section aria-labelledby="jobs-heading">
      <h2 id="jobs-heading">Background jobs</h2>
      {replicas === null && (
        <p className="error">The deployment could not read its list of replicas, so their jobs are not shown.</p>
      )}
      {replicas !== null && (
        <p role="status">
          {told === 0 && 'No replica has reported its jobs yet.'}
          {told > 0 && bad.length === 0 && `No job keeps failing on ${count(told, 'replica')}.`}
          {bad.length > 0 && `${count(bad.length, 'job')} ${bad.length === 1 ? 'keeps' : 'keep'} failing. The deployment goes on serving.`}
          {told > 0 && silent > 0 && ` ${count(silent, 'replica')} ${silent === 1 ? 'is' : 'are'} not reporting.`}
          {again > 0 && ` ${count(again, 'job')} failed a moment ago and ${again === 1 ? 'tries' : 'try'} again by ${again === 1 ? 'itself' : 'themselves'}.`}
          {settling > 0 && ` ${count(settling, 'job')} ${settling === 1 ? 'works' : 'work'} again. The deep check says degraded until that has lasted.`}
        </p>
      )}
      {bad.length > 0 && (
        <ul className="jobs-trouble" role="list" aria-label="Jobs that keep failing">
          {bad.map(({ node, job }) => (
            <Trouble key={`${node} ${job.job}`} node={node} job={job} />
          ))}
        </ul>
      )}
      <GivenUp health={props.health} />
      {all.map((r) => (
        <ReplicaJobs key={r.node} replica={r} />
      ))}
      {off.length > 0 && (
        <details className="logs">
          <summary>{count(off.length, 'job')} this deployment does not run</summary>
          <dl className="facts" aria-label="Jobs this deployment does not run">
            {off.map(([name, w]) => (
              <div key={name} className="jobs-off">
                <dt className="mono small">{name}</dt>
                <dd>{w.reason ?? 'It gives no reason.'}</dd>
              </div>
            ))}
          </dl>
        </details>
      )}
    </section>
  );
}
