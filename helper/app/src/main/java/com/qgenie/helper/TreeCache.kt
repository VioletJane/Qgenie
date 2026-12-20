package com.qgenie.helper

/** 仅由服务主线程访问。数据和节点引用一起发布，序号只在成功构树后推进。 */
internal class TreeCache<T : Any>(private val clock: () -> Long) {
    companion object {
        const val MAX_AGE_MS = 500L
    }

    private var value: T? = null
    private var started = 0L
    private var seq = System.currentTimeMillis()

    fun invalidate() {
        value = null
    }

    fun forAction(want: Long): T? = value?.takeIf { want == seq }

    // 在主线程实际执行时判断，排队期间完成的构树也能复用。
    fun read(allowCache: Boolean, build: (Long) -> T?): Pair<T, Long?>? {
        val now = clock()
        val age = now - started
        if (allowCache && age in 0 until MAX_AGE_MS) {
            value?.let { return it to age }
        }
        invalidate()
        val fresh = build(seq + 1) ?: return null
        seq++
        started = now
        value = fresh
        return fresh to null
    }
}
