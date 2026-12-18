-- trace_processor query -f android-nav-trace.sql <capture.pftrace>
-- Intentional main-process scope: exclude isolated WebView and remote services.
WITH apps AS (
  SELECT upid, name FROM process WHERE name IN
    ('com.therikky.lane', 'app.oryva.nativepreview', 'app.oryva.nativepreview.fixture')
), cpu AS (
  SELECT upid, sum(s.dur) AS runtime
  FROM sched s JOIN thread t USING (utid)
  WHERE s.dur > 0 GROUP BY upid
), frames AS (
  SELECT upid, count(*) AS frame_count,
         sum(CASE WHEN present_type = 'Late Present' THEN 1 ELSE 0 END) AS late_frames,
         round(percentile(dur / 1e6, 95), 1) AS p95_ms
  FROM actual_frame_timeline_slice
  WHERE dur > 0 AND layer_name IS NOT NULL GROUP BY upid
), swaps AS (
  SELECT upid, count(*) AS egl_swaps
  FROM slice s JOIN thread_track tt ON tt.id = s.track_id
  JOIN thread t USING (utid)
  WHERE s.name = 'eglSwapBuffers' GROUP BY upid
)
SELECT apps.name, round(runtime / 1e6, 1) AS cpu_ms,
       round(100.0 * runtime / (trace_end() - trace_start()), 1) AS cpu_pct_one_core,
       frame_count, late_frames, p95_ms, egl_swaps
FROM apps JOIN cpu USING (upid)
LEFT JOIN frames USING (upid) LEFT JOIN swaps USING (upid);
