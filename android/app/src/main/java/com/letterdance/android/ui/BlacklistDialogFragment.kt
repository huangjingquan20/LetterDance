package com.letterdance.android.ui

import android.app.Dialog
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.drawable.Drawable
import android.os.Build
import android.os.Bundle
import android.text.Editable
import android.text.TextWatcher
import android.view.LayoutInflater
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.BaseAdapter
import androidx.core.content.ContextCompat
import androidx.fragment.app.DialogFragment
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.letterdance.android.R
import com.letterdance.android.config.ConfigRepository
import com.letterdance.android.config.LetterDanceConfig
import com.letterdance.android.databinding.DialogBlacklistBinding
import com.letterdance.android.databinding.ItemBlacklistEntryBinding
import com.letterdance.android.databinding.ItemLauncherAppBinding
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.text.Collator
import java.util.Locale

/**
 * 应用黑名单管理对话框：
 * - 查看并移除已拉黑包名（已安装应用自动显示图标与应用名称）
 * - 手动输入包名添加
 * - 查询已安装桌面应用（MAIN/LAUNCHER，已在 AndroidManifest `<queries>` 声明）快速搜索与切换
 */
class BlacklistDialogFragment : DialogFragment() {

    private var _binding: DialogBlacklistBinding? = null
    private val binding get() = _binding!!

    private lateinit var configRepository: ConfigRepository

    private var installedApps: List<InstalledAppInfo> = emptyList()
    private var appMetadataByPackage: Map<String, InstalledAppInfo> = emptyMap()
    private var currentConfig: LetterDanceConfig = LetterDanceConfig()
    private var searchQuery: String = ""

    private lateinit var blacklistAdapter: BlacklistAdapter
    private lateinit var installedAppsAdapter: InstalledAppsAdapter

    override fun onCreateDialog(savedInstanceState: Bundle?): Dialog {
        val ctx = requireContext()
        configRepository = ConfigRepository.getInstance(ctx)
        _binding = DialogBlacklistBinding.inflate(layoutInflater)

        blacklistAdapter = BlacklistAdapter(layoutInflater) { pkg ->
            removePackage(pkg)
        }
        installedAppsAdapter = InstalledAppsAdapter(layoutInflater)

        binding.lvCurrentBlacklist.adapter = blacklistAdapter
        binding.lvInstalledApps.adapter = installedAppsAdapter

        binding.btnAddManualPackage.setOnClickListener {
            submitManualPackage()
        }
        binding.etManualPackage.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_DONE) {
                submitManualPackage()
                true
            } else {
                false
            }
        }
        binding.etManualPackage.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                binding.tilManualPackage.error = null
            }

            override fun afterTextChanged(s: Editable?) = Unit
        })

        binding.etSearchApps.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                searchQuery = s?.toString()?.trim().orEmpty()
                renderInstalledApps()
            }

            override fun afterTextChanged(s: Editable?) = Unit
        })

        binding.lvInstalledApps.setOnItemClickListener { _, _, position, _ ->
            val app = installedAppsAdapter.getItem(position)
            togglePackage(app.packageName)
        }

        val dialog = MaterialAlertDialogBuilder(ctx)
            .setTitle(R.string.dialog_blacklist_title)
            .setView(binding.root)
            .setPositiveButton(R.string.btn_close, null)
            .create()

        lifecycleScope.launch {
            loadInstalledLauncherApps()
        }

        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                configRepository.configFlow.collect { cfg ->
                    currentConfig = cfg
                    renderBlacklist()
                    renderInstalledApps()
                }
            }
        }

        return dialog
    }

    override fun onDestroyView() {
        super.onDestroyView()
        _binding = null
    }

    private suspend fun loadInstalledLauncherApps() {
        val ctx = context ?: return
        val pm = ctx.packageManager
        val loaded = withContext(Dispatchers.IO) {
            val intent = Intent(Intent.ACTION_MAIN).apply {
                addCategory(Intent.CATEGORY_LAUNCHER)
            }
            val resolved = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                pm.queryIntentActivities(intent, PackageManager.ResolveInfoFlags.of(0L))
            } else {
                @Suppress("DEPRECATION")
                pm.queryIntentActivities(intent, 0)
            }

            val dedup = linkedMapOf<String, InstalledAppInfo>()
            for (info in resolved) {
                val pkg = info.activityInfo?.packageName?.trim().orEmpty()
                if (pkg.isEmpty() || dedup.containsKey(pkg)) continue
                val label = runCatching { info.loadLabel(pm).toString().trim() }
                    .getOrDefault(pkg)
                    .ifEmpty { pkg }
                val icon = runCatching { info.loadIcon(pm) }.getOrNull()
                dedup[pkg] = InstalledAppInfo(
                    packageName = pkg,
                    label = label,
                    icon = icon,
                )
            }
            val collator = Collator.getInstance(Locale.CHINA)
            dedup.values.sortedWith { a, b -> collator.compare(a.label, b.label) }
        }

        if (_binding == null) return
        installedApps = loaded
        appMetadataByPackage = loaded.associateBy { it.packageName.lowercase(Locale.ROOT) }
        renderBlacklist()
        renderInstalledApps()
    }

    private fun submitManualPackage() {
        val raw = binding.etManualPackage.text?.toString()?.trim().orEmpty()
        if (raw.isEmpty() || raw.any { it.isWhitespace() } || !raw.contains('.')) {
            binding.tilManualPackage.error = getString(R.string.blacklist_invalid_pkg)
            return
        }
        if (currentConfig.isPackageBlacklisted(raw)) {
            binding.tilManualPackage.error = getString(R.string.blacklist_duplicate_pkg)
            return
        }
        binding.tilManualPackage.error = null
        configRepository.update { cfg ->
            cfg.copy(blacklistPackages = cfg.blacklistPackages + raw)
        }
        binding.etManualPackage.setText("")
    }

    private fun removePackage(pkg: String) {
        configRepository.update { cfg ->
            val next = cfg.blacklistPackages
                .filterNot { it.trim().equals(pkg.trim(), ignoreCase = true) }
                .toSet()
            cfg.copy(blacklistPackages = next)
        }
    }

    private fun togglePackage(pkg: String) {
        configRepository.update { cfg ->
            val next = if (cfg.isPackageBlacklisted(pkg)) {
                cfg.blacklistPackages
                    .filterNot { it.trim().equals(pkg.trim(), ignoreCase = true) }
                    .toSet()
            } else {
                cfg.blacklistPackages + pkg
            }
            cfg.copy(blacklistPackages = next)
        }
    }

    private fun renderBlacklist() {
        val b = _binding ?: return
        val packages = currentConfig.blacklistPackages.sortedBy { it.lowercase(Locale.ROOT) }
        b.tvCurrentBlacklistHeader.text = getString(R.string.blacklist_section_current_fmt, packages.size)
        if (packages.isEmpty()) {
            b.tvBlacklistEmpty.visibility = View.VISIBLE
            b.lvCurrentBlacklist.visibility = View.GONE
        } else {
            b.tvBlacklistEmpty.visibility = View.GONE
            b.lvCurrentBlacklist.visibility = View.VISIBLE
        }
        blacklistAdapter.submit(packages, appMetadataByPackage)
    }

    private fun renderInstalledApps() {
        val b = _binding ?: return
        val q = searchQuery.lowercase(Locale.ROOT)
        val filtered = if (q.isEmpty()) {
            installedApps
        } else {
            installedApps.filter {
                it.label.lowercase(Locale.ROOT).contains(q) ||
                    it.packageName.lowercase(Locale.ROOT).contains(q)
            }
        }
        if (filtered.isEmpty()) {
            b.tvInstalledAppsEmpty.visibility = View.VISIBLE
            b.lvInstalledApps.visibility = View.GONE
        } else {
            b.tvInstalledAppsEmpty.visibility = View.GONE
            b.lvInstalledApps.visibility = View.VISIBLE
        }
        installedAppsAdapter.submit(filtered, currentConfig)
    }

    private data class InstalledAppInfo(
        val packageName: String,
        val label: String,
        val icon: Drawable?,
    )

    private class BlacklistAdapter(
        private val inflater: LayoutInflater,
        private val onRemove: (String) -> Unit,
    ) : BaseAdapter() {

        private var items: List<String> = emptyList()
        private var metadata: Map<String, InstalledAppInfo> = emptyMap()

        fun submit(newItems: List<String>, newMeta: Map<String, InstalledAppInfo>) {
            items = newItems
            metadata = newMeta
            notifyDataSetChanged()
        }

        override fun getCount(): Int = items.size

        override fun getItem(position: Int): String = items[position]

        override fun getItemId(position: Int): Long = items[position].hashCode().toLong()

        override fun getView(position: Int, convertView: View?, parent: ViewGroup?): View {
            val rowBinding = if (convertView == null) {
                ItemBlacklistEntryBinding.inflate(inflater, parent, false).also {
                    it.root.tag = it
                }
            } else {
                convertView.tag as ItemBlacklistEntryBinding
            }

            val pkg = items[position]
            val meta = metadata[pkg.lowercase(Locale.ROOT)]
            if (meta != null) {
                rowBinding.tvAppName.text = meta.label
                rowBinding.tvPackageName.text = pkg
                rowBinding.tvPackageName.visibility = View.VISIBLE
                if (meta.icon != null) {
                    rowBinding.ivAppIcon.setImageDrawable(meta.icon)
                } else {
                    rowBinding.ivAppIcon.setImageResource(R.mipmap.ic_launcher_round)
                }
            } else {
                rowBinding.tvAppName.text = pkg
                rowBinding.tvPackageName.text = ""
                rowBinding.tvPackageName.visibility = View.GONE
                rowBinding.ivAppIcon.setImageDrawable(
                    ContextCompat.getDrawable(rowBinding.root.context, R.drawable.ic_apps),
                )
                rowBinding.ivAppIcon.setColorFilter(
                    ContextCompat.getColor(rowBinding.root.context, R.color.md_theme_onSurfaceVariant),
                )
            }
            if (meta != null) {
                rowBinding.ivAppIcon.clearColorFilter()
            }

            rowBinding.btnRemoveBlacklist.setOnClickListener {
                onRemove(pkg)
            }
            return rowBinding.root
        }
    }

    private class InstalledAppsAdapter(
        private val inflater: LayoutInflater,
    ) : BaseAdapter() {

        private var items: List<InstalledAppInfo> = emptyList()
        private var config: LetterDanceConfig = LetterDanceConfig()

        fun submit(newItems: List<InstalledAppInfo>, newConfig: LetterDanceConfig) {
            items = newItems
            config = newConfig
            notifyDataSetChanged()
        }

        override fun getCount(): Int = items.size

        override fun getItem(position: Int): InstalledAppInfo = items[position]

        override fun getItemId(position: Int): Long = items[position].packageName.hashCode().toLong()

        override fun getView(position: Int, convertView: View?, parent: ViewGroup?): View {
            val rowBinding = if (convertView == null) {
                ItemLauncherAppBinding.inflate(inflater, parent, false).also {
                    it.root.tag = it
                }
            } else {
                convertView.tag as ItemLauncherAppBinding
            }

            val app = items[position]
            val blacklisted = config.isPackageBlacklisted(app.packageName)
            rowBinding.tvLauncherLabel.text = app.label
            rowBinding.tvLauncherPackage.text = app.packageName
            if (app.icon != null) {
                rowBinding.ivLauncherIcon.setImageDrawable(app.icon)
            } else {
                rowBinding.ivLauncherIcon.setImageResource(R.mipmap.ic_launcher_round)
            }

            val ctx = rowBinding.root.context
            rowBinding.btnToggleAppBlacklist.text = ctx.getString(
                if (blacklisted) R.string.blacklist_app_status_added else R.string.blacklist_app_status_add,
            )
            rowBinding.btnToggleAppBlacklist.alpha = if (blacklisted) 0.72f else 1.0f
            return rowBinding.root
        }
    }

    companion object {
        const val TAG = "BlacklistDialogFragment"
    }
}
