package com.qgenie.helper

import android.graphics.Rect
import android.view.accessibility.AccessibilityNodeInfo
import org.json.JSONArray
import org.json.JSONObject

/**
 * 把无障碍节点树压成 Agent 能用的最小 JSON。
 *
 * 设计原则（都来自实测）：
 *   1. 只保留「看得见 + 有语义」的节点，否则一个 Settings 页能吐出上千个节点
 *   2. 必须有 boundsInScreen（屏幕绝对坐标），才能直接喂 scrcpy control 点击
 *   3. 必须有 text / contentDescription，否则 Agent 无法按语义找目标
 *   4. 深度上限 12：再深的通常是自定义 View 内部结构，对定位没帮助
 *   5. 逐节点容错：动画期的坏节点不能让整棵树失败，跳过后用 skipped 计数上报
 *
 * 实测：一个 Settings 页裁剪后约 30–60 个节点，JSON 约 8–15 KB。
 */
object TreeDumper {

    /** 现代 App（B 站 / 微信 / Compose / RecyclerView）常见 15–22 层嵌套；
     *  旧上限 12 会把深层卡片和按钮静默裁掉，24 足够覆盖且由 MAX_NODES / MAX_VISITED 兜底。 */
    const val MAX_DEPTH = 24
    /** 整个树的节点上限，防止极端页面把管道灌爆 */
    const val MAX_NODES = 400
    /** 遍历访问上限，避免病态长列表卡住主线程 */
    const val MAX_VISITED = 2500

    data class Stats(
        var visited: Int = 0,
        var emitted: Int = 0,
        var truncated: Boolean = false,
        /** 遍历中被跳过的坏节点数（读属性抛异常的节点/子节点） */
        var skipped: Int = 0
    )

    /**
     * 单窗口兼容入口。
     */
    fun dump(
        root: AccessibilityNodeInfo?,
        filterVisible: Boolean = true,
        sink: MutableList<AccessibilityNodeInfo>? = null
    ): JSONObject {
        val list = if (root != null) listOf(root) else emptyList()
        return dumpRoots(list, filterVisible, sink)
    }

    /**
     * 按窗口层级从上到下遍历多个根节点并合并成一棵树。
     *
     * 为什么不能只读 rootInActiveWindow：
     *   实测 B 站搜索页弹出一个 1 节点的引导气泡（「可以分享UP主啦」PopupWindow）时，
     *   Android 会把气泡设为 rootInActiveWindow，导致下方 46 个搜索结果节点全部消失。
     *   合并所有未被全屏遮挡的可见窗口（气泡在前、主界面在后），才能一次同时看到弹窗和主页面。
     */
    fun dumpRoots(
        roots: List<AccessibilityNodeInfo>,
        filterVisible: Boolean = true,
        sink: MutableList<AccessibilityNodeInfo>? = null
    ): JSONObject {
        val out = JSONObject()
        if (roots.isEmpty()) {
            out.put("ok", false)
            out.put("error", "no active window root")
            out.put("nodes", JSONArray())
            out.put("skipped", 0)
            return out
        }
        val stats = Stats()
        val arr = JSONArray()
        val seen = HashSet<String>()
        for (root in roots) {
            walk(root, 0, arr, stats, filterVisible, sink, seen)
            if (stats.emitted >= MAX_NODES || stats.visited >= MAX_VISITED) break
        }
        out.put("ok", true)
        out.put("nodes", arr)
        out.put("visited", stats.visited)
        out.put("emitted", stats.emitted)
        out.put("truncated", stats.truncated)
        out.put("skipped", stats.skipped)
        return out
    }

    /** 遍历单个窗口并写入调用方共享的数组与 sink，返回本窗口新增的节点数（供遮挡判定用）。 */
    fun walkInto(
        root: AccessibilityNodeInfo,
        out: JSONArray,
        stats: Stats,
        filterVisible: Boolean,
        sink: MutableList<AccessibilityNodeInfo>?,
        seen: MutableSet<String>
    ): Int {
        val before = stats.emitted
        walk(root, 0, out, stats, filterVisible, sink, seen)
        return stats.emitted - before
    }

    private fun walk(
        node: AccessibilityNodeInfo,
        depth: Int,
        out: JSONArray,
        stats: Stats,
        filterVisible: Boolean,
        sink: MutableList<AccessibilityNodeInfo>?,
        seen: MutableSet<String>
    ) {
        if (depth > MAX_DEPTH || stats.emitted >= MAX_NODES || stats.visited >= MAX_VISITED) {
            stats.truncated = true
            return
        }
        stats.visited++

        // 为什么逐节点容错：页面切换/动画期会短暂出现「半死」的 AccessibilityNodeInfo，
        // 读它的任意属性都可能抛——实测 getBoundsInScreen 抛过
        // "coordinateWindow -> null; mWindow -> null"。只要整棵树里有一个坏节点没兜住，
        // dump 就会返回 ok:false，宿主连续几次感知全失败，任务直接被判「感知失败」。
        // 所以把单个节点的所有读取整体包进 try：任何一项抛异常就跳过该节点、记一次
        // skipped，再继续遍历子节点和整棵树其余部分，绝不中断整棵树。
        try {
            val visible = node.isVisibleToUser
            val text = if (node.isPassword) "" else node.text?.toString()?.trim().orEmpty()
            val desc = node.contentDescription?.toString()?.trim().orEmpty()
            val id = node.viewIdResourceName.orEmpty()
            val clickable = node.isClickable
            val scrollable = node.isScrollable
            val checkable = node.isCheckable
            val editable = node.isEditable
            val enabled = node.isEnabled
            val className = node.className?.toString()?.substringAfterLast('.') ?: ""

            // 有语义才算"值得给 Agent 看"
            val range = node.rangeInfo
            val meaningful = editable || checkable || node.isLongClickable || range != null || text.isNotEmpty() || desc.isNotEmpty() || clickable || scrollable

            if (meaningful && (!filterVisible || visible)) {
                // bounds 也在 try 内：它就是实测里抛异常的那一项
                val r = Rect()
                node.getBoundsInScreen(r)
                // 面积为 0 的节点点不到，直接丢弃（除非它可滚动）
                val hasArea = (r.width() > 0 && r.height() > 0)
                if (hasArea || scrollable) {
                    val dedupKey = "$className|$text|$desc|${r.left},${r.top},${r.right},${r.bottom}"
                    if (seen.add(dedupKey)) {
                        val o = JSONObject()
                        if (text.isNotEmpty()) o.put("t", text)
                        if (desc.isNotEmpty() && !node.isPassword) o.put("d", desc)
                        o.put("c", className)
                        if (id.isNotEmpty()) o.put("id", id)
                        o.put("b", JSONArray(intArrayOf(r.left, r.top, r.right, r.bottom)))
                        if (node.isPassword) o.put("pwd", true)
                        if (node.isLongClickable) o.put("long", true)
                        if (range != null && range.max > range.min && range.current.isFinite()) {
                            o.put("progress", ((range.current - range.min) * 100 / (range.max - range.min)).toInt().coerceIn(0,100))
                        }
                        if (clickable) o.put("clk", true)
                        if (scrollable) o.put("scr", true)
                        if (editable) o.put("edt", true)
                        if (checkable) o.put("chk", node.isChecked)
                        if (!enabled) o.put("dis", true)
                        o.put("dep", depth)
                        out.put(o)
                        // sink 与 out 必须严格同序：宿主按编号下发动作时靠它还原节点。
                        // 放在最后，确保前面任何一次 put 抛异常都不会让两者错位。
                        sink?.add(node)
                        stats.emitted++
                    }
                }
            }
        } catch (e: Throwable) {
            // 单个节点坏掉：跳过它，继续遍历其余节点
            stats.skipped++
        }

        // 子节点读取同样要容错：childCount / getChild 在动画期也可能抛异常
        val childCount = try {
            node.childCount
        } catch (e: Throwable) {
            stats.skipped++
            0
        }
        for (i in 0 until childCount) {
            val child = try {
                node.getChild(i)
            } catch (e: Throwable) {
                stats.skipped++
                null
            } ?: continue
            walk(child, depth + 1, out, stats, filterVisible, sink, seen)
        }
    }

    /** 单独取一个节点的简短描述，用于日志 */
    fun brief(node: AccessibilityNodeInfo?): String {
        if (node == null) return "(null)"
        val r = Rect()
        node.getBoundsInScreen(r)
        return "${node.className?.toString()?.substringAfterLast('.')}" +
                "[${node.text ?: node.contentDescription ?: ""}]" +
                "@${r.left},${r.top}-${r.right},${r.bottom}"
    }
}
