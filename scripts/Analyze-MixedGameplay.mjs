// Analyze real native gameplay events, not UI FPS or boot frames.
import fs from 'node:fs';

const file = process.argv[2];
if (!file) throw new Error('Usage: node scripts/Analyze-MixedGameplay.mjs <output.log>');
const events = fs.readFileSync(file, 'utf8').split(/\r?\n/).flatMap(line => {
  if (!line.startsWith('WGR_EVENT ')) return [];
  try { return [JSON.parse(line.slice(10))]; } catch { return []; }
});
let activePhase = 'unclassified';
const samples = [];
for (const event of events) {
  if (event.type === 'native_stress_camera_anchor' || event.type === 'native_stress_vehicle') activePhase = 'jets';
  if (event.type === 'native_stress_finished') activePhase = 'after_jets';
  if (event.type === 'native_gameplay_observation') activePhase = event.phase;
  if (event.type === 'native_gameplay_finished') activePhase = 'after';
  if (event.type === 'game-fps' && Number.isFinite(event.payload?.fps) && Number.isFinite(event.payload?.world_elapsed_ms)) {
    const previous = samples.at(-1);
    const p = event.payload;
    const duration = p.sample_duration_ms ?? (previous ? p.world_elapsed_ms-previous.world_elapsed_ms : null);
    samples.push({...p, duration_ms: Number.isFinite(duration)&&duration>0?duration:null, phase: activePhase,
      disk_hits_delta: previous ? p.io?.disk_hits-previous.io?.disk_hits : null,
      disk_wait_delta_ms: previous ? p.io?.disk_db_wait_ms-previous.io?.disk_db_wait_ms : null,
      disk_verify_delta_ms: previous ? p.io?.disk_verify_ms-previous.io?.disk_verify_ms : null,
      transport_fetch_delta: previous ? p.io?.transport_fetches-previous.io?.transport_fetches : null,
      pipeline_delta: previous ? p.render?.live_pipelines-previous.render?.live_pipelines : null});
  }
}
const stats = rows => {
  if (!rows.length) return null;
  const fps = rows.map(p => p.fps).sort((a,b) => a-b);
  const timed = rows.filter(p=>p.duration_ms!==null);
  const measured = rows.filter(p=>Number.isFinite(p.frame_intervals?.count));
  const available = rows.map(p=>p.system_memory?.available_mib).filter(Number.isFinite);
  const committed = rows.map(p=>p.system_memory?.committed_mib).filter(Number.isFinite);
  return {samples: fps.length, min: fps[0], mean: fps.reduce((a,b)=>a+b,0)/fps.length,
    weighted_mean: timed.length?timed.reduce((n,p)=>n+p.fps*p.duration_ms,0)/timed.reduce((n,p)=>n+p.duration_ms,0):null,
    median: fps.length%2 ? fps[fps.length>>1] : (fps[fps.length/2-1]+fps[fps.length/2])/2,
    max: fps.at(-1), below60: fps.filter(x=>x<60).length,
    frame_intervals_over_budget: measured.length?measured.reduce((n,p)=>n+(p.frame_intervals?.over_60fps_budget??0),0):null,
    frame_intervals_measured: measured.reduce((n,p)=>n+p.frame_intervals.count,0),
    peak_ram_mib: Math.max(...rows.map(p=>p.process_working_set_mib??0)),
    min_available_ram_mib: available.length?Math.min(...available):null,
    peak_system_commit_mib: committed.length?Math.max(...committed):null,
    peak_pipelines: Math.max(...rows.map(p=>p.render?.live_pipelines??0))};
};
const finish = events.findLast(e=>e.type==='native_gameplay_finished') ?? null;
const jets = events.findLast(e=>e.type==='native_stress_finished') ?? null;
const observations = events.filter(e=>e.type==='native_gameplay_observation');
const last = samples.at(-1);
const total = stats(samples);
const active = stats(samples.filter(p=>p.phase!=='after'));
const worst = samples.toSorted((a,b)=>a.fps-b.fps).slice(0,8).map(p=>({
  t_ms:p.world_elapsed_ms, phase:p.phase, fps:p.fps,
  p99_frame_us:p.frame_intervals?.p99_us??null, available_mib:p.system_memory?.available_mib??null,
  working_set_mib:p.process_working_set_mib, disk_hits_delta:p.disk_hits_delta,
  disk_wait_delta_ms:p.disk_wait_delta_ms, disk_verify_delta_ms:p.disk_verify_delta_ms,
  transport_fetch_delta:p.transport_fetch_delta, pipeline_delta:p.pipeline_delta}));
const evidence = {
  jets: jets?.destroyed===18 && jets?.bursts===36 && jets?.peak_on_screen===18,
  walking: observations.some(e=>e.phase==='walk' && e.distance>10),
  police_wanted: (finish?.max_wanted??0)>=3,
  cars_destroyed: (finish?.cars_destroyed??0)>=3,
  flight: finish?.seated===true && (finish?.flight_distance??0)>500,
  completed: !!finish
};
console.log(JSON.stringify({file, world:total, active_replay:active, worst_windows:worst, duration_ms:last?.world_elapsed_ms??null,
  phases:Object.fromEntries(['unclassified','jets','after_jets','walk','traffic_and_police','flight','after'].map(name=>[name,stats(samples.filter(p=>p.phase===name))])),
  last_render:last?.render??null, physics_warnings:last?.physics_scratch_warnings??null, jets, finish, evidence,
  gameplay_passed:Object.values(evidence).every(Boolean), fps_passed:!!total&&total.min>=60,
  strict_passed:Object.values(evidence).every(Boolean)&&!!total&&total.min>=60&&total.frame_intervals_measured>0&&total.frame_intervals_over_budget===0&&last?.physics_scratch_warnings===0&&last?.render?.validation_errors===0&&last?.render?.skipped_draws===0},null,2));
