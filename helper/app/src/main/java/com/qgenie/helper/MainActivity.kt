package com.qgenie.helper

import android.app.Activity
import android.os.Bundle
import android.util.Log

/**
 * 空 Activity，只为了让 APK 有一个可以 `am start` 的入口。
 *
 * 作用：安装后跑一次 `am start -n com.qgenie.helper/.MainActivity`，
 * 系统会把 App 从「已安装未运行」状态拉起来，某些 ROM 上无障碍服务的绑定会更顺。
 * 服务本身不需要 Activity 存活。
 */
class MainActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i(TreeService.TAG, "MainActivity started, service connected=${TreeService.connected}")
        // 立刻关掉自己，不留界面
        finish()
    }
}
