package com.qgenie.helper

import android.accessibilityservice.AccessibilityService
import android.graphics.Rect
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeoutException
import java.util.concurrent.TimeUnit

/**
 * Qgenie 的感知服务。
 *
 * 为什么需要它：`uiautomator dump` 实测 2099ms，`dumpsys activity top` 只有坐标没有文本。
 * 无障碍服务是唯一能同时拿到「文本 + 坐标 + 可点击性」且速度在 20–60ms 的路径。
 *
 * 两条通道：
 *   1. 被动（logcat）：屏幕变化时推送快照，宿主常驻监听
 *   2. 主动（socket）：宿主随时要一份最新的，不等事件
 * 实测发现的必要性：画面静止时被动通道不产新快照，缓存会旧到 10 秒以上，
 * 那种树不能用来做决策，所以主动通道是必须的。
 */
class TreeService : AccessibilityService() {

    companion object {
        const val TAG = "QGENIE_TREE"
        /** 被动通道的事件合并窗口 */
        const val THROTTLE_MS = 100L
        /** 主动取树时等待主线程的最长时间 */
        const val SYNC_TIMEOUT_MS = 1500L
        private const val UNAVAILABLE = """{"ok":false,"error":"service unavailable"}"""

        /** 服务是否已连上 */
        @Volatile
        var connected = false
            private set
    }

    private data class Frame(val json: String, val nodes: List<AccessibilityNodeInfo>)
    private val handler = Handler(Looper.getMainLooper())
    private val cache = TreeCache<Frame>(SystemClock::elapsedRealtime)
    private val delayed = Runnable { snapshot(allowCache = true) }
    private var server: TreeServer? = null

    override fun onServiceConnected() {
        super.onServiceConnected()
        connected = true
        server?.stop()
        server = TreeServer(this).also { it.start() }
        scheduleRebuild(0)
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // 事件类型由 accessibility_service_config.xml 统一订阅。
        if (event != null) scheduleRebuild(THROTTLE_MS)
    }

    private fun scheduleRebuild(delay: Long) {
        // 立即作废，不能等到防抖窗口结束才让旧编号失效。
        cache.invalidate()
        handler.removeCallbacks(delayed)
        handler.postDelayed(delayed, delay)
    }

    override fun onInterrupt() {
        cache.invalidate()
    }

    override fun onDestroy() {
        connected = false
        handler.removeCallbacks(delayed)
        cache.invalidate()
        server?.stop()
        server = null
        super.onDestroy()
    }

    // 所有读写都经过同一主线程队列。超时撤回没开始的任务，防止稍后误执行。
    private fun onMain(block: () -> String): String {
        val task = FutureTask<String> { if (server != null) block() else UNAVAILABLE }
        if (!handler.post(task)) return UNAVAILABLE
        return try {
            task.get(SYNC_TIMEOUT_MS, TimeUnit.MILLISECONDS)
        } catch (_: TimeoutException) {
            handler.removeCallbacks(task)
            task.cancel(false)
            Log.w(TAG, "request timeout")
            """{"ok":false,"error":"timeout"}"""
        } catch (e: Exception) {
            handler.removeCallbacks(task)
            JSONObject().put("ok", false).put("error", e.message ?: "request failed").toString()
        }
    }

    fun snapshotBlocking(allowCache: Boolean): String = onMain { snapshot(allowCache) }

    private fun snapshot(allowCache: Boolean): String {
        // 主动请求在延迟任务之前到达时接管构树，稍后无需再遍历一次。
        handler.removeCallbacks(delayed)
        val (frame, age) = cache.read(allowCache, ::rebuild)
            ?: return """{"ok":false,"error":"empty tree"}"""
        if (age == null) return frame.json
        // 已序列化的 JSON 只补一个数值字段，不重新遍历节点或反序列化。
        return frame.json.dropLast(1) + ""","cache_age_ms":$age}"""
    }

    /**
     * 多窗口合并抓取：
     *   1. 优先从 windows（flagRetrieveInteractiveWindows）按 layer 从高到低遍历所有 TYPE_APPLICATION 窗口。
     *      这样当应用弹出小气泡/PopupWindow（如 B 站「可以分享UP主啦」1 节点引导泡）盖在主界面上时，
     *      先采气泡、因它未遮满全屏继续采下方主窗口，避免主界面 46 个节点被气泡吞掉。
     *   2. 一旦某个窗口占满屏幕（≥88% 屏幕面积）且已经产出 ≥3 个节点，停止继续往下穿，
     *      防止把被遮挡的下层历史 Activity 节点混进来。
     *   3. 如果所有应用窗口都产出 0 个节点，再兜底扫描非状态栏/非导航栏的 TYPE_SYSTEM 弹窗（如系统权限框）。
     */
    private fun dumpVisibleWindows(sink: MutableList<AccessibilityNodeInfo>): JSONObject {
        val dm = resources.displayMetrics
        val screenArea = (dm.widthPixels.toLong() * dm.heightPixels.toLong()).coerceAtLeast(1L)
        val out = JSONArray()
        val stats = TreeDumper.Stats()
        val seen = HashSet<String>()
        val seenWinIds = HashSet<Int>()

        val allWins = try {
            windows?.sortedByDescending { it.layer } ?: emptyList()
        } catch (e: Throwable) {
            Log.w(TAG, "getWindows failed: ${e.message}")
            emptyList()
        }

        val appWins = allWins.filter { it.type == AccessibilityWindowInfo.TYPE_APPLICATION }
        var walkedAnyRoot = false

        for (win in appWins) {
            val root = try { win.root } catch (_: Throwable) { null } ?: continue
            seenWinIds.add(win.id)
            walkedAnyRoot = true
            val emittedHere = TreeDumper.walkInto(root, out, stats, true, sink, seen)
            val bounds = Rect()
            try { win.getBoundsInScreen(bounds) } catch (_: Throwable) {}
            val area = bounds.width().toLong().coerceAtLeast(0L) * bounds.height().toLong().coerceAtLeast(0L)
            // 占满屏幕且已产出足够节点的顶层应用窗口会遮住下方旧 Activity，停止穿透
            if (area * 100 >= screenArea * 88 && emittedHere >= 3) {
                break
            }
            if (stats.emitted >= TreeDumper.MAX_NODES || stats.visited >= TreeDumper.MAX_VISITED) {
                break
            }
        }

        // 确保 rootInActiveWindow 一定被涵盖（某些系统版本或弹窗不在 TYPE_APPLICATION 列表里）
        val active = try { rootInActiveWindow } catch (_: Throwable) { null }
        if (active != null && (!walkedAnyRoot || !seenWinIds.contains(active.windowId))) {
            walkedAnyRoot = true
            TreeDumper.walkInto(active, out, stats, true, sink, seen)
        }

        // 应用窗口全空时，兜底检查系统交互弹窗（排除极扁的状态栏/导航条）
        if (stats.emitted == 0) {
            val sysWins = allWins.filter { it.type == AccessibilityWindowInfo.TYPE_SYSTEM }
            for (win in sysWins) {
                val bounds = Rect()
                try { win.getBoundsInScreen(bounds) } catch (_: Throwable) {}
                val h = bounds.height()
                if (h < dm.heightPixels / 8) continue // 跳过顶部状态栏/底部导航条
                val root = try { win.root } catch (_: Throwable) { null } ?: continue
                walkedAnyRoot = true
                TreeDumper.walkInto(root, out, stats, true, sink, seen)
                if (stats.emitted >= TreeDumper.MAX_NODES) break
            }
        }

        if (!walkedAnyRoot) {
            return JSONObject()
                .put("ok", false)
                .put("error", "no active window root")
                .put("nodes", JSONArray())
                .put("skipped", 0)
        }
        return JSONObject()
            .put("ok", true)
            .put("nodes", out)
            .put("visited", stats.visited)
            .put("emitted", stats.emitted)
            .put("truncated", stats.truncated)
            .put("skipped", stats.skipped)
    }

    private fun rebuild(seq: Long): Frame? {
        val t0 = System.nanoTime()
        val sink = ArrayList<AccessibilityNodeInfo>()
        val json = try {
            dumpVisibleWindows(sink)
        } catch (e: Throwable) {
            // 某些页面读窗口会抛，不能让它把服务带崩
            sink.clear()
            JSONObject().put("ok", false).put("error", e.message ?: "dump failed")
        }
        if (!json.optBoolean("ok") || sink.isEmpty()) return null
        val ms = (System.nanoTime() - t0) / 1_000_000.0
        val body = json.put("seq", seq).put("build_ms", ms).toString()
        Log.i(TAG, "SNAP $seq ${"%.1f".format(ms)}ms nodes=${sink.size} $body")
        return Frame(body, sink)
    }

    fun actBlocking(req: String): String = onMain {
        val o = JSONObject(req)
        if (o.optString("op") == "apps") {
            val intent = android.content.Intent(android.content.Intent.ACTION_MAIN)
                .addCategory(android.content.Intent.CATEGORY_LAUNCHER)
            val entries = JSONArray()
            packageManager.queryIntentActivities(intent, 0).distinctBy { it.activityInfo.packageName }.forEach {
                entries.put(JSONArray().put(it.loadLabel(packageManager).toString().take(80)).put(it.activityInfo.packageName))
            }
            return@onMain JSONObject().put("ok", true).put("via", entries.toString()).toString()
        }
        val frame = cache.forAction(o.optLong("seq", -1L))
            ?: return@onMain """{"ok":false,"error":"stale-snapshot"}"""
        // 动作本身即可改变界面，不能依赖系统一定及时发出下一次事件。
        cache.invalidate()
        Actuator.run(this, frame.nodes, o).toString()
    }
}
