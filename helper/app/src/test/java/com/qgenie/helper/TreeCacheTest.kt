package com.qgenie.helper

import org.junit.Assert.*
import org.junit.Test

class TreeCacheTest {
    private var now = 0L
    private var builds = 0
    private val cache = TreeCache<Long> { now }

    private fun read(allow: Boolean = true) = cache.read(allow) { seq ->
        builds++
        seq
    }!!

    @Test fun 排队读取共用一次构树且不延长有效期() {
        val first = read()
        assertNull(first.second)
        repeat(8) { assertEquals(first.first to 0L, read()) }
        now = 499
        assertEquals(first.first to 499L, read())
        assertEquals(1, builds)
        now = 500
        assertNotEquals(first.first, read().first)
        assertEquals(2, builds)
    }

    @Test fun 收到事件时旧编号立即失效() {
        val seq = read().first
        assertEquals(seq, cache.forAction(seq))
        cache.invalidate()
        assertNull(cache.forAction(seq))
        val next = read().first
        assertNotEquals(seq, next)
        assertNull(cache.forAction(seq))
        assertEquals(next, cache.forAction(next))
    }

    @Test fun 同一毫秒内强制刷新也会得到新编号() {
        val seq = read().first
        val next = read(false)
        assertNull(next.second)
        assertNotEquals(seq, next.first)
        assertNull(cache.forAction(seq))
        assertEquals(next.first, read().first)
    }

    @Test fun 刷新失败不沿用旧快照也不消耗编号() {
        val seq = read().first
        assertNull(cache.read(false) { null })
        assertNull(cache.forAction(seq))
        assertEquals(seq + 1, read().first)
    }

    @Test fun 构树时间计入缓存年龄() {
        val seq = cache.read(true) { now += 510; it }!!.first
        assertNotEquals(seq, read().first)
    }
}
