package com.qgenie.helper

import android.accessibilityservice.AccessibilityService
import android.graphics.Rect
import android.graphics.Path
import android.accessibilityservice.GestureDescription
import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityNodeInfo.AccessibilityAction
import org.json.JSONObject

/**
 * 按「编号」执行动作。
 *
 * 为什么不让宿主发坐标：坐标是**渲染结果的快照**，而控件会动、会重排、会被弹窗遮住。
 * 模型看到 [12] 是「发送」按钮，真正要执行的是「点第 12 个节点」——让无障碍自己去
 * 找那个节点的可点击祖先，比在宿主算一个中心点可靠得多。实测桌面图标就是典型：
 * 「图标 + 下方文字」两段，文字中心落在图标与文字之间的空隙，按坐标点必空。
 *
 * 编号只在当前快照内有效，所以每个动作先 `refresh()`：
 *   · refresh 返回 false（节点已消失）→ 回 {"ok":false,"error":"stale"}，宿主改走坐标兜底
 *   · 节点自己不可点 → 向上找最多 4 层可点击祖先，且祖先 bounds 必须包含目标中心
 *
 * 全部在主线程执行（无障碍 API 的硬要求），由 TreeService 负责调度。
 */
object Actuator {

    private const val MAX_ANCESTOR_DEPTH = 4

    fun run(service: AccessibilityService, nodes: List<AccessibilityNodeInfo>, req: JSONObject): JSONObject {
        val ref = req.optInt("ref", -1)
        if (ref < 0 || ref >= nodes.size) return fail("bad-ref")
        val raw = nodes[ref]
        // refresh() 是"编号是否还有效"的唯一判据：界面变了它就成了空壳
        if (!raw.refresh()) return fail("stale")

        return when (req.optString("op")) {
            "click" -> click(raw, req.optBoolean("long", false))
            "progress" -> {
                val range = raw.rangeInfo ?: return fail("not-range")
                val pct = req.optInt("value", -1)
                if (!raw.isEnabled || pct !in 0..100 || range.max <= range.min) return fail("invalid-range")
                val args = Bundle().apply {
                    putFloat(AccessibilityNodeInfo.ACTION_ARGUMENT_PROGRESS_VALUE,
                        range.min + (range.max - range.min) * pct / 100f)
                }
                if (raw.performAction(AccessibilityAction.ACTION_SET_PROGRESS.id, args)) ok("progress")
                else fail("progress-refused")
            }
            "pinch" -> {
                val rect = Rect().also { raw.getBoundsInScreen(it) }
                val radius = rect.width() * 0.38f
                if (!raw.isEnabled || radius < 16 || rect.height() < 8) return fail("invalid-area")
                val scale = req.optInt("value", 0) / 100f
                if (scale !in 0.25f..4f || scale == 1f) return fail("bad-scale")
                val gesture = GestureDescription.Builder()
                for (sign in listOf(-1, 1)) {
                    val start = sign * radius / maxOf(1f, scale)
                    val path = Path().apply {
                        moveTo(rect.exactCenterX() + start, rect.exactCenterY())
                        lineTo(rect.exactCenterX() + start * scale, rect.exactCenterY())
                    }
                    gesture.addStroke(GestureDescription.StrokeDescription(path, 0, 320))
                }
                if (service.dispatchGesture(gesture.build(), null, null)) ok("pinch") else fail("pinch-refused")
            }
            "text" -> setText(raw, req.optString("text"))
            "scroll" -> scroll(raw, req.optString("dir"))
            else -> fail("bad-op")
        }
    }

    private fun click(node: AccessibilityNodeInfo, long: Boolean): JSONObject {
        val action = if (long) AccessibilityNodeInfo.ACTION_LONG_CLICK else AccessibilityNodeInfo.ACTION_CLICK
        fun able(n: AccessibilityNodeInfo) =
            n.isEnabled && if (long) n.isLongClickable else n.isClickable

        if (able(node) && node.performAction(action)) return ok("node")
        if (!node.isEnabled) return fail("disabled")

        // 文字本身不接收点击时，手指落在那个位置会打到它所在的可点行
        val self = Rect().also { node.getBoundsInScreen(it) }
        val cx = self.centerX()
        val cy = self.centerY()
        var parent: AccessibilityNodeInfo? = node.parent
        var depth = 0
        while (parent != null && depth < MAX_ANCESTOR_DEPTH) {
            val r = Rect()
            parent.getBoundsInScreen(r)
            if (able(parent) && r.contains(cx, cy)) {
                return if (parent.performAction(action)) ok("ancestor") else fail("ancestor-refused")
            }
            parent = parent.parent
            depth++
        }
        // 交给宿主：它知道视频帧尺寸，能用坐标手势收尾
        return fail("no-node-action")
    }

    /**
     * 输入文字。
     *
     * 用 ACTION_SET_TEXT 而不是 `input text` 的两个原因：
     *   1. `input text` 只支持 ASCII，中文完全没法输入
     *   2. 它走的是按键注入，不问焦点在谁身上；SET_TEXT 明确替换这个输入框的内容
     * 密码框由宿主的风险闸门先拦，这里不再判断。
     */
    private fun setText(node: AccessibilityNodeInfo, text: String): JSONObject {
        if (!node.isEditable) return fail("not-editable")
        if (!node.isFocused && !node.performAction(AccessibilityNodeInfo.ACTION_FOCUS)) {
            return fail("focus-refused")
        }
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text)
        }
        return if (node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)) ok("text")
        else fail("text-refused")
    }

    /** 滚动。优先节点自带的滚动动作，比自己造滑动手势稳（不会误触列表里的条目）。 */
    private fun scroll(node: AccessibilityNodeInfo, dir: String): JSONObject {
        if (!node.isScrollable) return fail("not-scrollable")
        val action = when (dir) {
            "up" -> AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD
            "left" -> return if (node.performAction(AccessibilityAction.ACTION_SCROLL_LEFT.id)) ok("scroll-left") else fail("scroll-refused")
            "right" -> return if (node.performAction(AccessibilityAction.ACTION_SCROLL_RIGHT.id)) ok("scroll-right") else fail("scroll-refused")
            "down" -> AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
            else -> return fail("bad-direction")
        }
        // 能拿到"只滚一屏"的精细动作就用它，比 FORWARD 的滚动量更可控
        val fine = if (dir == "up") AccessibilityAction.ACTION_SCROLL_UP.id
        else AccessibilityAction.ACTION_SCROLL_DOWN.id
        if (node.actionList.any { it.id == fine }) {
            if (node.performAction(fine)) return ok("scroll-fine")
        }
        return if (node.performAction(action)) ok("scroll") else fail("scroll-refused")
    }

    private fun ok(via: String) = JSONObject().put("ok", true).put("via", via)

    private fun fail(why: String) = JSONObject().put("ok", false).put("error", why)
}
