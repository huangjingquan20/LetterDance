package com.letterdance.android.service

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/**
 * 无障碍服务运行态诊断快照。
 * 隐私保证：仅包含计数、包名与状态，绝不记录或暴露任何明文按键字符。
 */
data class ServiceDiagnostics(
    val connected: Boolean = false,
    val globallyActive: Boolean = false,
    val overlayVisible: Boolean = false,
    val activeParticleCount: Int = 0,
    val totalSpawns: Long = 0L,
    val imeCommitCount: Long = 0L,
    val passwordBulletCount: Long = 0L,
    val blacklistedSkips: Long = 0L,
    val fullscreenSkips: Long = 0L,
    val lastStrategy: String = "none",
    val lastPackage: String = "",
    val lastError: String? = null,
)

/**
 * 无障碍服务、通知栏/磁贴与 UI 设置页之间的线程安全状态桥接。
 */
object ServiceStateBridge {
    private val _serviceConnected = MutableStateFlow(false)
    val serviceConnected: StateFlow<Boolean> = _serviceConnected.asStateFlow()

    private val _diagnostics = MutableStateFlow(ServiceDiagnostics())
    val diagnostics: StateFlow<ServiceDiagnostics> = _diagnostics.asStateFlow()

    @Volatile
    private var cancelAllHandler: (() -> Unit)? = null

    @Volatile
    private var toggleEnabledHandler: (() -> Unit)? = null

    @Volatile
    private var openSettingsHandler: (() -> Unit)? = null

    fun isGloballyActive(configEnabled: Boolean): Boolean {
        return _serviceConnected.value && configEnabled
    }

    fun setServiceConnected(connected: Boolean) {
        _serviceConnected.value = connected
        _diagnostics.update { current ->
            if (connected) {
                current.copy(connected = true)
            } else {
                current.copy(
                    connected = false,
                    globallyActive = false,
                    overlayVisible = false,
                    activeParticleCount = 0,
                )
            }
        }
    }

    fun updateDiagnostics(transform: (ServiceDiagnostics) -> ServiceDiagnostics) {
        _diagnostics.update { current ->
            val updated = transform(current)
            if (_serviceConnected.value) {
                updated.copy(connected = true)
            } else {
                updated.copy(
                    connected = false,
                    globallyActive = false,
                    overlayVisible = false,
                    activeParticleCount = 0,
                )
            }
        }
    }

    fun publishDiagnostics(snapshot: ServiceDiagnostics) {
        _diagnostics.value = if (_serviceConnected.value) {
            snapshot.copy(connected = true)
        } else {
            snapshot.copy(
                connected = false,
                globallyActive = false,
                overlayVisible = false,
                activeParticleCount = 0,
            )
        }
    }

    fun registerServiceCallbacks(
        onCancelAll: (() -> Unit)?,
        onToggleEnabled: (() -> Unit)?,
        onOpenSettings: (() -> Unit)? = null,
    ) {
        cancelAllHandler = onCancelAll
        toggleEnabledHandler = onToggleEnabled
        if (onOpenSettings != null) {
            openSettingsHandler = onOpenSettings
        }
    }

    fun setCancelAllCallback(handler: (() -> Unit)?) {
        cancelAllHandler = handler
    }

    fun setToggleEnabledCallback(handler: (() -> Unit)?) {
        toggleEnabledHandler = handler
    }

    fun setOpenSettingsCallback(handler: (() -> Unit)?) {
        openSettingsHandler = handler
    }

    fun clearServiceCallbacks() {
        cancelAllHandler = null
        toggleEnabledHandler = null
        openSettingsHandler = null
    }

    fun requestCancelAll() {
        cancelAllHandler?.invoke()
    }

    fun requestToggleEnabled() {
        toggleEnabledHandler?.invoke()
    }

    fun requestOpenSettings() {
        openSettingsHandler?.invoke()
    }
}
