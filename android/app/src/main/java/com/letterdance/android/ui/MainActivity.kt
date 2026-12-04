package com.letterdance.android.ui

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.DialogInterface
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.Editable
import android.text.TextWatcher
import android.view.View
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.appcompat.app.AppCompatDelegate
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.google.android.material.slider.Slider
import com.google.android.material.snackbar.Snackbar
import com.letterdance.android.R
import com.letterdance.android.config.AnimationPreset
import com.letterdance.android.config.ConfigRepository
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.config.PerformanceTier
import com.letterdance.android.databinding.ActivityMainBinding
import com.letterdance.android.databinding.DialogJsonConfigBinding
import com.letterdance.android.service.ServiceDiagnostics
import com.letterdance.android.service.ServiceStateBridge
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * LetterDance 主设置与实时试验场界面。
 */
class MainActivity : AppCompatActivity() {

    private lateinit var binding: ActivityMainBinding
    private lateinit var configRepository: ConfigRepository
    private lateinit var playgroundController: PlaygroundPreviewController

    private var isSyncingUi = false
    private var isPasswordPreviewExpanded = false

    private val notificationPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        updateNotificationBannerVisibility(configRepository.current())
        showMessage(
            getString(
                if (granted) R.string.notif_perm_granted else R.string.notif_perm_denied,
            ),
        )
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        AppCompatDelegate.setDefaultNightMode(AppCompatDelegate.MODE_NIGHT_NO)
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.light(Color.TRANSPARENT, Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.light(Color.TRANSPARENT, Color.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        configRepository = ConfigRepository.getInstance(this)
        playgroundController = PlaygroundPreviewController(
            overlayContainer = binding.playgroundOverlayLayer,
            normalEditText = binding.etPlaygroundNormal,
            passwordEditText = binding.etPlaygroundPassword,
        )

        setupEdgeToEdgeInsets()
        setupTopStatusControls()
        setupPlaygroundControls()
        setupCoreAnimationControls()
        setupAdvancedControls()
        observeState()
    }

    override fun onResume() {
        super.onResume()
        val cfg = configRepository.current()
        val connected = ServiceStateBridge.serviceConnected.value
        renderStatusAndPlayground(
            config = cfg,
            connected = connected,
            diagnostics = ServiceStateBridge.diagnostics.value,
        )
        updateNotificationBannerVisibility(cfg)
    }

    override fun onDestroy() {
        playgroundController.dispose()
        super.onDestroy()
    }

    private fun setupEdgeToEdgeInsets() {
        val initialLeft = binding.scrollView.paddingLeft
        val initialTop = binding.scrollView.paddingTop
        val initialRight = binding.scrollView.paddingRight
        val initialBottom = binding.scrollView.paddingBottom

        ViewCompat.setOnApplyWindowInsetsListener(binding.scrollView) { view, insets ->
            val mask = WindowInsetsCompat.Type.systemBars() or
                WindowInsetsCompat.Type.displayCutout() or
                WindowInsetsCompat.Type.ime()
            val bars = insets.getInsets(mask)
            view.setPadding(
                initialLeft + bars.left,
                initialTop + bars.top,
                initialRight + bars.right,
                initialBottom + bars.bottom,
            )
            insets
        }
        ViewCompat.requestApplyInsets(binding.scrollView)
    }

    private fun setupTopStatusControls() {
        binding.switchGlobalEnabled.setOnCheckedChangeListener { _, isChecked ->
            if (isSyncingUi) return@setOnCheckedChangeListener
            configRepository.update { it.copy(enabled = isChecked) }
        }

        binding.btnOpenAccessibility.setOnClickListener {
            openAccessibilitySettings()
        }

        binding.btnGrantNotification.setOnClickListener {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
    }

    private fun setupPlaygroundControls() {
        binding.btnTogglePasswordPreview.setOnClickListener {
            isPasswordPreviewExpanded = !isPasswordPreviewExpanded
            binding.layoutPasswordPreview.visibility =
                if (isPasswordPreviewExpanded) View.VISIBLE else View.GONE
            binding.btnTogglePasswordPreview.text = getString(
                if (isPasswordPreviewExpanded) {
                    R.string.btn_toggle_password_preview_hide
                } else {
                    R.string.btn_toggle_password_preview_show
                },
            )
            if (isPasswordPreviewExpanded) {
                binding.etPlaygroundPassword.requestFocus()
            } else {
                playgroundController.cancelAnimations()
            }
        }
    }

    private fun setupCoreAnimationControls() {
        binding.btnResetDefaults.setOnClickListener {
            configRepository.resetToDefaults()
            showMessage(getString(R.string.msg_reset_defaults_done))
        }

        binding.chipPresetPureFloat.setOnClickListener {
            applyPreset(AnimationPreset.PURE_FLOAT)
        }
        binding.chipPresetLivelyJitter.setOnClickListener {
            applyPreset(AnimationPreset.LIVELY_JITTER)
        }
        binding.chipPresetBouncyJoy.setOnClickListener {
            applyPreset(AnimationPreset.BOUNCY_JOY)
        }
        binding.chipPresetSoftBreathe.setOnClickListener {
            applyPreset(AnimationPreset.SOFT_BREATHE)
        }

        binding.sliderDuration.addOnChangeListener { _, value, fromUser ->
            val ms = value.roundToInt()
            binding.tvDurationValue.text = getString(R.string.unit_ms_fmt, ms)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(durationMs = ms) }
            }
        }

        binding.sliderFloatDistance.addOnChangeListener { _, value, fromUser ->
            binding.tvFloatDistanceValue.text = getString(R.string.unit_dp_fmt, value)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(floatDistanceDp = value) }
            }
        }

        binding.sliderJitterAmplitude.addOnChangeListener { _, value, fromUser ->
            binding.tvJitterAmplitudeValue.text = getString(R.string.unit_dp_fmt, value)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(jitterAmplitudeDp = value) }
            }
        }

        binding.sliderJitterRotation.addOnChangeListener { _, value, fromUser ->
            binding.tvJitterRotationValue.text = getString(R.string.unit_deg_fmt, value)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(jitterRotationDeg = value) }
            }
        }
    }

    private fun setupAdvancedControls() {
        binding.toggleGroupPerformanceTier.addOnButtonCheckedListener { _, checkedId, isChecked ->
            if (!isChecked || isSyncingUi) return@addOnButtonCheckedListener
            val tier = when (checkedId) {
                R.id.btnTierHigh -> PerformanceTier.HIGH
                R.id.btnTierEco -> PerformanceTier.ECO
                else -> PerformanceTier.BALANCED
            }
            configRepository.update { it.copy(performanceTier = tier) }
        }

        binding.sliderStagger.addOnChangeListener { _, value, fromUser ->
            val ms = value.roundToInt()
            binding.tvStaggerValue.text = getString(R.string.unit_ms_fmt, ms)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(staggerMs = ms) }
            }
        }

        binding.sliderOpacity.addOnChangeListener { _, value, fromUser ->
            val pct = value.roundToInt()
            binding.tvOpacityValue.text = getString(R.string.unit_percent_fmt, pct)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(opacity = pct / 100f) }
            }
        }

        binding.sliderFontSize.addOnChangeListener { _, value, fromUser ->
            binding.tvFontSizeValue.text = getString(R.string.unit_sp_fmt, value)
            if (fromUser && !isSyncingUi) {
                configRepository.update { it.copy(fontSizeSp = value) }
            }
        }

        binding.switchBgMask.setOnCheckedChangeListener { _, isChecked ->
            if (isSyncingUi) return@setOnCheckedChangeListener
            configRepository.update { it.copy(enableBgMask = isChecked) }
        }
        binding.switchImePinyin.setOnCheckedChangeListener { _, isChecked ->
            if (isSyncingUi) return@setOnCheckedChangeListener
            configRepository.update { it.copy(imeShowPinyin = isChecked) }
        }
        binding.switchAutoDisableFullscreen.setOnCheckedChangeListener { _, isChecked ->
            if (isSyncingUi) return@setOnCheckedChangeListener
            configRepository.update { it.copy(autoDisableFullscreen = isChecked) }
        }
        binding.switchKeepAliveNotification.setOnCheckedChangeListener { _, isChecked ->
            if (isSyncingUi) return@setOnCheckedChangeListener
            configRepository.update { it.copy(keepAliveNotification = isChecked) }
            if (isChecked && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
                PackageManager.PERMISSION_GRANTED
            ) {
                notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
        binding.switchBootAutoStart.setOnCheckedChangeListener { _, isChecked ->
            if (isSyncingUi) return@setOnCheckedChangeListener
            configRepository.update { it.copy(bootAutoStart = isChecked) }
        }

        binding.btnManageBlacklist.setOnClickListener {
            if (supportFragmentManager.findFragmentByTag(BlacklistDialogFragment.TAG) == null) {
                BlacklistDialogFragment().show(supportFragmentManager, BlacklistDialogFragment.TAG)
            }
        }

        binding.btnExportJson.setOnClickListener {
            showExportJsonDialog()
        }
        binding.btnImportJson.setOnClickListener {
            showImportJsonDialog()
        }
    }

    private fun observeState() {
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                combine(
                    configRepository.configFlow,
                    ServiceStateBridge.serviceConnected,
                    ServiceStateBridge.diagnostics,
                ) { cfg, connected, diagnostics ->
                    Triple(cfg, connected, diagnostics)
                }.collect { (cfg, connected, diagnostics) ->
                    renderConfig(cfg)
                    renderStatusAndPlayground(cfg, connected, diagnostics)
                }
            }
        }
    }

    private fun renderConfig(cfg: LetterDanceConfig) {
        isSyncingUi = true
        try {
            if (binding.switchGlobalEnabled.isChecked != cfg.enabled) {
                binding.switchGlobalEnabled.isChecked = cfg.enabled
            }

            // 预设高亮
            syncPresetChipHighlight(cfg)

            // 核心滑块
            binding.sliderDuration.setValueSafely(cfg.durationMs.toFloat())
            binding.tvDurationValue.text = getString(R.string.unit_ms_fmt, cfg.durationMs)

            binding.sliderFloatDistance.setValueSafely(cfg.floatDistanceDp)
            binding.tvFloatDistanceValue.text = getString(R.string.unit_dp_fmt, cfg.floatDistanceDp)

            binding.sliderJitterAmplitude.setValueSafely(cfg.jitterAmplitudeDp)
            binding.tvJitterAmplitudeValue.text =
                getString(R.string.unit_dp_fmt, cfg.jitterAmplitudeDp)

            binding.sliderJitterRotation.setValueSafely(cfg.jitterRotationDeg)
            binding.tvJitterRotationValue.text =
                getString(R.string.unit_deg_fmt, cfg.jitterRotationDeg)

            // 性能档位
            val tierBtnId = when (cfg.performanceTier) {
                PerformanceTier.HIGH -> R.id.btnTierHigh
                PerformanceTier.BALANCED -> R.id.btnTierBalanced
                PerformanceTier.ECO -> R.id.btnTierEco
            }
            if (binding.toggleGroupPerformanceTier.checkedButtonId != tierBtnId) {
                binding.toggleGroupPerformanceTier.check(tierBtnId)
            }

            // 次级滑块
            binding.sliderStagger.setValueSafely(cfg.staggerMs.toFloat())
            binding.tvStaggerValue.text = getString(R.string.unit_ms_fmt, cfg.staggerMs)

            val opacityPct = (cfg.opacity * 100f).roundToInt().coerceIn(10, 100)
            binding.sliderOpacity.setValueSafely(opacityPct.toFloat())
            binding.tvOpacityValue.text = getString(R.string.unit_percent_fmt, opacityPct)

            binding.sliderFontSize.setValueSafely(cfg.fontSizeSp)
            binding.tvFontSizeValue.text = getString(R.string.unit_sp_fmt, cfg.fontSizeSp)

            // 开关
            if (binding.switchBgMask.isChecked != cfg.enableBgMask) {
                binding.switchBgMask.isChecked = cfg.enableBgMask
            }
            if (binding.switchImePinyin.isChecked != cfg.imeShowPinyin) {
                binding.switchImePinyin.isChecked = cfg.imeShowPinyin
            }
            if (binding.switchAutoDisableFullscreen.isChecked != cfg.autoDisableFullscreen) {
                binding.switchAutoDisableFullscreen.isChecked = cfg.autoDisableFullscreen
            }
            if (binding.switchKeepAliveNotification.isChecked != cfg.keepAliveNotification) {
                binding.switchKeepAliveNotification.isChecked = cfg.keepAliveNotification
            }
            if (binding.switchBootAutoStart.isChecked != cfg.bootAutoStart) {
                binding.switchBootAutoStart.isChecked = cfg.bootAutoStart
            }

            // 黑名单计数
            binding.tvBlacklistSummary.text =
                getString(R.string.blacklist_summary_fmt, cfg.blacklistPackages.size)

            updateNotificationBannerVisibility(cfg)
        } finally {
            isSyncingUi = false
        }
    }

    private fun renderStatusAndPlayground(
        config: LetterDanceConfig,
        connected: Boolean,
        diagnostics: ServiceDiagnostics,
    ) {
        val globallyActive = ServiceStateBridge.isGloballyActive(config.enabled)

        val (statusTextRes, bgColorRes, dotColorRes, fgColorRes) = when {
            globallyActive -> Quad(
                R.string.status_global_running,
                R.color.status_active_bg,
                R.color.status_active_dot,
                R.color.status_active_fg,
            )

            connected -> Quad(
                R.string.status_global_paused,
                R.color.status_paused_bg,
                R.color.status_paused_dot,
                R.color.status_paused_fg,
            )

            else -> Quad(
                R.string.status_preview_mode,
                R.color.status_preview_bg,
                R.color.status_preview_dot,
                R.color.status_preview_fg,
            )
        }

        binding.tvStatusBadge.setText(statusTextRes)
        binding.tvStatusBadge.setTextColor(ContextCompat.getColor(this, fgColorRes))
        ViewCompat.setBackgroundTintList(
            binding.statusBadgeContainer,
            ColorStateList.valueOf(ContextCompat.getColor(this, bgColorRes)),
        )
        ViewCompat.setBackgroundTintList(
            binding.statusBadgeDot,
            ColorStateList.valueOf(ContextCompat.getColor(this, dotColorRes)),
        )

        binding.tvDiagnosticsSummary.text = if (connected) {
            getString(
                R.string.status_diagnostics_template,
                diagnostics.totalSpawns,
                diagnostics.lastStrategy,
            )
        } else {
            getString(R.string.status_diagnostics_preview_hint)
        }

        // 当全局无障碍服务连接且启用时，立即让位关闭本地试验场预览，避免双层重影
        if (globallyActive) {
            binding.tvPlaygroundModeBadge.setText(R.string.playground_mode_global_yield)
            binding.tvPlaygroundModeBadge.setTextColor(
                ContextCompat.getColor(this, R.color.status_active_fg),
            )
            ViewCompat.setBackgroundTintList(
                binding.tvPlaygroundModeBadge,
                ColorStateList.valueOf(ContextCompat.getColor(this, R.color.status_active_bg)),
            )
        } else {
            binding.tvPlaygroundModeBadge.setText(R.string.playground_mode_local)
            binding.tvPlaygroundModeBadge.setTextColor(
                ContextCompat.getColor(this, R.color.status_preview_fg),
            )
            ViewCompat.setBackgroundTintList(
                binding.tvPlaygroundModeBadge,
                ColorStateList.valueOf(ContextCompat.getColor(this, R.color.status_preview_bg)),
            )
        }

        playgroundController.updateState(previewActive = !globallyActive, config = config)
    }

    private fun updateNotificationBannerVisibility(config: LetterDanceConfig) {
        val shouldShow = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            config.keepAliveNotification &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        binding.bannerNotificationPermission.visibility = if (shouldShow) View.VISIBLE else View.GONE
    }

    private fun applyPreset(preset: AnimationPreset) {
        configRepository.update { preset.applyTo(it) }
        syncPresetChipHighlight(configRepository.current())
    }

    private fun syncPresetChipHighlight(cfg: LetterDanceConfig) {
        val activePreset = AnimationPreset.matchingOrNull(cfg)
        val targetChipId = when (activePreset) {
            AnimationPreset.PURE_FLOAT -> R.id.chipPresetPureFloat
            AnimationPreset.LIVELY_JITTER -> R.id.chipPresetLivelyJitter
            AnimationPreset.BOUNCY_JOY -> R.id.chipPresetBouncyJoy
            AnimationPreset.SOFT_BREATHE -> R.id.chipPresetSoftBreathe
            null -> View.NO_ID
        }
        if (targetChipId == View.NO_ID) {
            binding.chipGroupPresets.clearCheck()
        } else if (binding.chipGroupPresets.checkedChipId != targetChipId) {
            binding.chipGroupPresets.check(targetChipId)
        }
    }

    private fun openAccessibilitySettings() {
        val primaryIntent = Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)
        val launched = runCatching { startActivity(primaryIntent) }.isSuccess
        if (!launched) {
            val fallbackOk = runCatching { startActivity(Intent(Settings.ACTION_SETTINGS)) }.isSuccess
            if (!fallbackOk) {
                showMessage(getString(R.string.accessibility_settings_unavailable))
            }
        }
    }

    private fun showExportJsonDialog() {
        val dialogBinding = DialogJsonConfigBinding.inflate(layoutInflater)
        val exported = configRepository.exportJson()
        dialogBinding.tilJsonPayload.hint = getString(R.string.dialog_export_json_hint)
        dialogBinding.etJsonPayload.setText(exported)
        dialogBinding.etJsonPayload.keyListener = null
        dialogBinding.etJsonPayload.setTextIsSelectable(true)

        MaterialAlertDialogBuilder(this)
            .setTitle(R.string.dialog_export_json_title)
            .setView(dialogBinding.root)
            .setNegativeButton(R.string.btn_close, null)
            .setPositiveButton(R.string.btn_copy_clipboard) { _, _ ->
                val clipboard = getSystemService(ClipboardManager::class.java)
                clipboard?.setPrimaryClip(ClipData.newPlainText("字母跳动配置", exported))
                showMessage(getString(R.string.msg_json_copied))
            }
            .show()
    }

    private fun showImportJsonDialog() {
        val dialogBinding = DialogJsonConfigBinding.inflate(layoutInflater)
        dialogBinding.tilJsonPayload.hint = getString(R.string.dialog_import_json_hint)
        dialogBinding.etJsonPayload.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                dialogBinding.tilJsonPayload.error = null
            }

            override fun afterTextChanged(s: Editable?) = Unit
        })

        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.dialog_import_json_title)
            .setView(dialogBinding.root)
            .setNeutralButton(R.string.btn_paste_clipboard, null)
            .setNegativeButton(R.string.btn_cancel, null)
            .setPositiveButton(R.string.btn_apply_import, null)
            .create()

        dialog.show()

        dialog.getButton(DialogInterface.BUTTON_NEUTRAL).setOnClickListener {
            val clipboard = getSystemService(ClipboardManager::class.java)
            val clipText = clipboard?.primaryClip
                ?.takeIf { it.itemCount > 0 }
                ?.getItemAt(0)
                ?.coerceToText(this)
                ?.toString()
                .orEmpty()
            if (clipText.isBlank()) {
                dialogBinding.tilJsonPayload.error = getString(R.string.msg_clipboard_empty)
            } else {
                dialogBinding.tilJsonPayload.error = null
                dialogBinding.etJsonPayload.setText(clipText)
            }
        }

        dialog.getButton(DialogInterface.BUTTON_POSITIVE).setOnClickListener {
            val raw = dialogBinding.etJsonPayload.text?.toString().orEmpty()
            val result = configRepository.importJson(raw)
            result.onSuccess {
                dialog.dismiss()
                showMessage(getString(R.string.msg_json_import_success))
            }.onFailure { err ->
                val detail = err.message ?: err.javaClass.simpleName
                val errorText = getString(R.string.msg_json_import_error_fmt, detail)
                dialogBinding.tilJsonPayload.error = errorText
                showMessage(errorText)
            }
        }
    }

    private fun showMessage(message: String) {
        Snackbar.make(binding.coordinatorRoot, message, Snackbar.LENGTH_SHORT).show()
    }

    private fun Slider.setValueSafely(raw: Float) {
        val clamped = raw.coerceIn(valueFrom, valueTo)
        val steps = ((clamped - valueFrom) / stepSize).roundToInt()
        val snapped = (valueFrom + steps * stepSize).coerceIn(valueFrom, valueTo)
        if (abs(value - snapped) > 0.0001f) {
            value = snapped
        }
    }

    private data class Quad<A, B, C, D>(
        val first: A,
        val second: B,
        val third: C,
        val fourth: D,
    )
}
