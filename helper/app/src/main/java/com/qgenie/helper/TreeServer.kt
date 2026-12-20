package com.qgenie.helper

import android.net.LocalServerSocket
import android.net.LocalSocket
import android.util.Log
import java.io.DataInputStream
import java.io.DataOutputStream
import java.util.concurrent.atomic.AtomicBoolean

/**
 * 本地 socket 服务，给宿主「按需要一份树」的能力。
 *
 * 为什么需要它：logcat 是被动的——只有屏幕变化时才产新快照。Agent 想立刻
 * 确认「现在屏幕上有什么」时，如果画面静止，缓存里的树可能已经十几秒旧了。
 * 实测遇到过 age_ms = 10578ms 的情况，那种树不能用来做决策。
 *
 * 协议（故意做得很小）：
 *   请求：1 字节命令
 *     0x01 = 强制取新树（兼容旧宿主）
 *     0x04 = 允许复用仍有效的短时快照
 *     0x02 = ping（只回长度 0）
 *   响应：4 字节大端长度 + 该长度的 UTF-8 JSON
 *
 * 用长度前缀而不是换行分隔，一是 JSON 里可能出现换行，二是能明确处理中文
 * （logcat 那条路在 Windows 上出现过中文乱码，socket 走纯字节就没这问题）。
 *
 * 走的通道是 localabstract（抽象命名空间），和 scrcpy 用同一套机制，
 * 宿主侧 `adb forward tcp:X localabstract:qgenie_tree` 就能连上，不需要任何权限。
 */
class TreeServer(private val service: TreeService) {

    companion object {
        const val TAG = TreeService.TAG
        /** adb forward 的目标名，宿主侧要一致 */
        const val SOCKET_NAME = "qgenie_tree"
        const val CMD_GET_TREE: Int = 0x01
        const val CMD_PING: Int = 0x02
        /** 按编号执行动作。命令字节之后跟 4 字节长度 + UTF-8 JSON 请求体 */
        const val CMD_ACT: Int = 0x03
        const val CMD_CACHED_TREE: Int = 0x04
        /** 单次响应上限，防止异常情况下把内存打满 */
        const val MAX_RESPONSE = 4 * 1024 * 1024
    }

    private var server: LocalServerSocket? = null
    private val running = AtomicBoolean(false)
    private var thread: Thread? = null

    fun start() {
        if (!running.compareAndSet(false, true)) return
        thread = Thread({
            try {
                // 绑不上要重试，不能一次失败就放弃。
                // 实测：无障碍服务重启时，上一个进程可能还占着 qgenie_tree 这个
                // 抽象命名空间 socket，此时 LocalServerSocket 抛 "Address already in use"。
                // 旧版直接退出，而且 running 还停在 true——于是 host 那边每次
                // ping/取树都超时，Agent 从此"看不见"，只能重启应用才好。
                var attempt = 0
                while (running.get()) {
                    val srv = try {
                        LocalServerSocket(SOCKET_NAME)
                    } catch (e: Throwable) {
                        attempt++
                        if (attempt == 1 || attempt % 10 == 0) {
                            Log.w(TAG, "bind failed (${e.message}), retry #$attempt")
                        }
                        if (attempt > 40) {
                            Log.e(TAG, "give up binding $SOCKET_NAME")
                            return@Thread
                        }
                        Thread.sleep(300)
                        continue
                    }
                    server = srv
                    attempt = 0
                    Log.i(TAG, "socket listening on $SOCKET_NAME")
                    while (running.get()) {
                        val client = try {
                            srv.accept()
                        } catch (e: Throwable) {
                            if (running.get()) Log.w(TAG, "accept failed: ${e.message}")
                            null
                        } ?: continue
                        handle(client)
                    }
                }
            } catch (e: Throwable) {
                Log.e(TAG, "server error: ${e.message}")
            } finally {
                // 关键：清掉 running，否则下一次 onServiceConnected 调 start()
                // 会被 compareAndSet 挡掉，socket 再也起不来。
                running.set(false)
                closeQuietly()
            }
        }, "qgenie-tree-server")
        thread?.isDaemon = true
        thread?.start()
    }

    fun stop() {
        running.set(false)
        closeQuietly()
    }

    private fun closeQuietly() {
        try {
            server?.close()
        } catch (_: Throwable) {
        }
        server = null
    }

    private fun handle(client: LocalSocket) {
        try {
            client.soTimeout = 3000
            val input = DataInputStream(client.inputStream)
            val output = DataOutputStream(client.outputStream)

            val cmd = input.read()
            when (cmd) {
                CMD_GET_TREE, CMD_CACHED_TREE -> {
                    val json = service.snapshotBlocking(allowCache = cmd == CMD_CACHED_TREE)
                    writeFrame(output, json)
                }
                CMD_PING -> writeFrame(output, "")
                CMD_ACT -> {
                    // 请求体：4 字节长度 + UTF-8 JSON。长度前缀是必需的——
                    // 动作里的 text 可能含换行和中文，任何分隔符方案都会踩坑。
                    val len = try { input.readInt() } catch (e: Throwable) { -1 }
                    if (len <= 0 || len > 64 * 1024) {
                        writeFrame(output, """{"ok":false,"error":"bad body"}""")
                    } else {
                        val buf = ByteArray(len)
                        input.readFully(buf)
                        val req = String(buf, Charsets.UTF_8)
                        writeFrame(output, service.actBlocking(req))
                    }
                }
                else -> writeFrame(output, """{"ok":false,"error":"bad command $cmd"}""")
            }
            output.flush()
        } catch (e: Throwable) {
            Log.w(TAG, "handle error: ${e.message}")
        } finally {
            try {
                client.close()
            } catch (_: Throwable) {
            }
        }
    }

    private fun writeFrame(out: DataOutputStream, text: String) {
        val bytes = text.toByteArray(Charsets.UTF_8)
        if (bytes.size > MAX_RESPONSE) {
            val msg = """{"ok":false,"error":"response too large"}""".toByteArray(Charsets.UTF_8)
            out.writeInt(msg.size)
            out.write(msg)
            return
        }
        out.writeInt(bytes.size)
        out.write(bytes)
    }
}
