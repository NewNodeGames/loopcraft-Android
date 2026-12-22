package ai.storyteller.loopcraft

import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.util.Log
import android.view.InputDevice
import android.view.MotionEvent
import android.view.PointerIcon
import android.view.View
import androidx.activity.OnBackPressedCallback
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import com.google.androidgamesdk.GameActivity
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors

/**
 * Hosts LoopCraft's native Rust `GameActivity` (`libloopcraft_android.so`).
 *
 * Bridges Android-specific OS integration to Rust:
 * - Storage Access Framework (open, save, export, import, folder trees for stems)
 * - Window insets (status/nav bars, display cutouts, soft keyboard IME height)
 * - Physical mouse / trackpad hover, buttons, wheel scroll, modifiers, and live `PointerIcon`
 * - Predictive back gesture -> Escape / moveTaskToBack
 * - Lifecycle pause/resume -> immediate autosave + AAudio stream pause/resume
 * - Audio focus loss/gain (phone calls, alarms, other media apps)
 * - Incoming `ACTION_VIEW` intents ("Open with LoopCraft")
 * - System font scale, reduced-motion animator scale, and bar icon polarity
 */
class MainActivity : GameActivity() {

    private data class PendingPicker(val mode: Int, val suggestedName: String)

    private val pendingPickers = ConcurrentHashMap<Int, PendingPicker>()
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private lateinit var audioManager: AudioManager
    private var focusRequest: AudioFocusRequest? = null

    private val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
        when (change) {
            AudioManager.AUDIOFOCUS_LOSS,
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT,
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> nativeOnAudioFocusChanged(true)
            AudioManager.AUDIOFOCUS_GAIN -> nativeOnAudioFocusChanged(false)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i(TAG, "LoopCraft Android v0.1.8 (versionCode=8) SAF write-back active")
        audioManager = getSystemService(Context.AUDIO_SERVICE) as AudioManager

        // Draw edge-to-edge under cutouts in sticky immersive fullscreen; swipe an edge to peek at bars.
        WindowCompat.setDecorFitsSystemWindows(window, false)
        setSystemBarLight(false)
        applyImmersiveFullscreen()

        val rootView: View = window.decorView
        ViewCompat.setOnApplyWindowInsetsListener(rootView) { _, insets ->
            val barsAndCutout = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout(),
            )
            val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
            nativeSetInsets(
                barsAndCutout.left,
                barsAndCutout.top,
                barsAndCutout.right,
                barsAndCutout.bottom,
                ime.bottom,
            )
            insets
        }
        ViewCompat.requestApplyInsets(rootView)

        onBackPressedDispatcher.addCallback(
            this,
            object : OnBackPressedCallback(true) {
                override fun handleOnBackPressed() {
                    nativeOnBackPressed()
                }
            },
        )

        handleViewIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleViewIntent(intent)
    }

    override fun onResume() {
        super.onResume()
        applyImmersiveFullscreen()
        requestAudioFocus()
        nativeOnResume()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            applyImmersiveFullscreen()
        }
    }

    override fun onPause() {
        nativeOnPause()
        abandonAudioFocus()
        super.onPause()
    }

    override fun onDestroy() {
        ioExecutor.shutdown()
        super.onDestroy()
    }

    // -----------------------------------------------------------------------
    // Mouse / trackpad / scroll wheel forwarding (winit 0.30 drops these on Android)
    // -----------------------------------------------------------------------

    private var mouseLogCount = 0

    private fun isMouseLikeEvent(ev: MotionEvent): Boolean {
        return when (ev.actionMasked) {
            MotionEvent.ACTION_SCROLL,
            MotionEvent.ACTION_HOVER_ENTER,
            MotionEvent.ACTION_HOVER_MOVE,
            MotionEvent.ACTION_HOVER_EXIT,
            MotionEvent.ACTION_BUTTON_PRESS,
            MotionEvent.ACTION_BUTTON_RELEASE -> true
            else -> {
                ev.buttonState != 0 ||
                    (ev.pointerCount > 0 && ev.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE) ||
                    ev.isFromSource(InputDevice.SOURCE_MOUSE) ||
                    ev.isFromSource(InputDevice.SOURCE_TRACKBALL)
            }
        }
    }

    private fun forwardMouseEvent(ev: MotionEvent, from: String) {
        val action = ev.actionMasked
        val scrollX = if (action == MotionEvent.ACTION_SCROLL) {
            ev.getAxisValue(MotionEvent.AXIS_HSCROLL)
        } else {
            0f
        }
        val scrollY = if (action == MotionEvent.ACTION_SCROLL) {
            ev.getAxisValue(MotionEvent.AXIS_VSCROLL)
        } else {
            0f
        }
        val actionButton = if (
            action == MotionEvent.ACTION_BUTTON_PRESS ||
            action == MotionEvent.ACTION_BUTTON_RELEASE
        ) {
            ev.actionButton
        } else {
            0
        }
        if (mouseLogCount < 40 &&
            action != MotionEvent.ACTION_HOVER_MOVE &&
            action != MotionEvent.ACTION_MOVE
        ) {
            mouseLogCount += 1
            val tool = if (ev.pointerCount > 0) ev.getToolType(0) else -1
            Log.i(
                TAG,
                "mouse[$from] action=$action src=0x${ev.source.toString(16)} tool=$tool " +
                    "btnState=${ev.buttonState} actBtn=$actionButton scroll=($scrollX,$scrollY)",
            )
        }
        nativeOnMouseEvent(
            action,
            ev.x,
            ev.y,
            actionButton,
            ev.buttonState,
            scrollX,
            scrollY,
            ev.metaState,
        )
    }

    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        if (isMouseLikeEvent(ev)) {
            forwardMouseEvent(ev, "touch")
            return true
        }
        return super.dispatchTouchEvent(ev)
    }

    override fun dispatchGenericMotionEvent(ev: MotionEvent): Boolean {
        if (isMouseLikeEvent(ev)) {
            forwardMouseEvent(ev, "generic")
            return true
        }
        return super.dispatchGenericMotionEvent(ev)
    }

    override fun processMotionEvent(ev: MotionEvent): Boolean {
        if (isMouseLikeEvent(ev)) {
            forwardMouseEvent(ev, "surface")
            return true
        }
        return super.processMotionEvent(ev)
    }

    private fun requestAudioFocus() {
        val attrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
            .build()
        val req = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(attrs)
            .setOnAudioFocusChangeListener(focusListener)
            .build()
        focusRequest = req
        val granted = audioManager.requestAudioFocus(req) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
        nativeOnAudioFocusChanged(!granted)
    }

    private fun abandonAudioFocus() {
        focusRequest?.let { audioManager.abandonAudioFocusRequest(it) }
        focusRequest = null
    }

    private fun handleViewIntent(intent: Intent?) {
        if (intent?.action != Intent.ACTION_VIEW) return
        val uri = intent.data ?: return
        ioExecutor.execute {
            val file = SafBridge.importDocument(this, uri, "imported.loopproj") ?: return@execute
            nativeOnOpenIntent(file.absolutePath, uri.toString())
        }
    }

    // -----------------------------------------------------------------------
    // Methods called from Rust (`apps/loopcraft-android/src/bridge.rs`)
    // -----------------------------------------------------------------------

    fun openSafPicker(requestId: Int, mode: Int, mime: String, suggestedName: String) {
        runOnUiThread {
            try {
                val intent = when (mode) {
                    MODE_OPEN_DOCUMENT -> Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                        addCategory(Intent.CATEGORY_OPENABLE)
                        type = mime.ifEmpty { "*/*" }
                    }
                    MODE_CREATE_DOCUMENT -> Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                        addCategory(Intent.CATEGORY_OPENABLE)
                        type = mime.ifEmpty { "application/octet-stream" }
                        if (suggestedName.isNotEmpty()) {
                            putExtra(Intent.EXTRA_TITLE, suggestedName)
                        }
                    }
                    MODE_OPEN_DOCUMENT_TREE, MODE_ADD_FOLDER -> Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
                    else -> {
                        nativeOnActivityResult(requestId, null, null, false)
                        return@runOnUiThread
                    }
                }
                pendingPickers[requestId] = PendingPicker(mode, suggestedName)
                @Suppress("DEPRECATION")
                startActivityForResult(intent, requestId)
            } catch (err: Exception) {
                Log.w(TAG, "openSafPicker failed: ${err.message}")
                pendingPickers.remove(requestId)
                nativeOnActivityResult(requestId, null, null, false)
            }
        }
    }

    @Deprecated("Handled via Activity result callback for dynamic JNI request IDs.")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        val pending = pendingPickers.remove(requestCode) ?: return
        if (resultCode != RESULT_OK || data?.data == null) {
            nativeOnActivityResult(requestCode, null, null, false)
            return
        }
        val uri = data.data ?: run {
            nativeOnActivityResult(requestCode, null, null, false)
            return
        }
        // Best-effort persistable permission for reopened projects / trees.
        try {
            val flags = data.flags and (
                Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                )
            if (flags != 0) {
                contentResolver.takePersistableUriPermission(uri, flags)
            }
        } catch (_: SecurityException) {
            // Some document providers return transient URIs; staging copy still works.
        }

        ioExecutor.execute {
            when (pending.mode) {
                MODE_OPEN_DOCUMENT -> {
                    val file = SafBridge.importDocument(
                        this,
                        uri,
                        pending.suggestedName.ifEmpty { "document.bin" },
                    )
                    nativeOnActivityResult(requestCode, file?.absolutePath, uri.toString(), false)
                }
                MODE_CREATE_DOCUMENT -> {
                    // Keep the destination file's name in step with the local staging name the
                    // engine writes (it appends the project extension when the sheet's name had none).
                    val finalUri = SafBridge.ensureExtension(this, uri, pending.suggestedName.ifEmpty { "export.bin" })
                    val file = SafBridge.allocateStagingFile(
                        this,
                        finalUri,
                        pending.suggestedName.ifEmpty { "export.bin" },
                    )
                    nativeOnActivityResult(requestCode, file.absolutePath, finalUri.toString(), false)
                }
                MODE_OPEN_DOCUMENT_TREE -> {
                    val dir = SafBridge.allocateStagingDir(this)
                    nativeOnActivityResult(requestCode, dir.absolutePath, uri.toString(), true)
                }
                MODE_ADD_FOLDER -> {
                    // The browser's Add folder reads the tree: import it into staging first so
                    // the folder it lists holds the real files, not an empty shell.
                    val dir = SafBridge.allocateStagingDir(this)
                    SafBridge.importTree(this, uri, dir)
                    nativeOnActivityResult(requestCode, dir.absolutePath, uri.toString(), true)
                }
                else -> nativeOnActivityResult(requestCode, null, null, false)
            }
        }
    }

    fun writeBackToSaf(localPath: String, safUri: String, isTree: Boolean) {
        ioExecutor.execute {
            SafBridge.writeBack(this, localPath, safUri, isTree)
        }
    }

    fun moveTaskToBackSafely() {
        runOnUiThread {
            moveTaskToBack(true)
        }
    }

    private fun applyImmersiveFullscreen() {
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        controller.systemBarsBehavior =
            WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        controller.hide(WindowInsetsCompat.Type.systemBars())
    }

    fun setSystemBarLight(light: Boolean) {
        runOnUiThread {
            val controller = WindowCompat.getInsetsController(window, window.decorView)
            controller.isAppearanceLightStatusBars = light
            controller.isAppearanceLightNavigationBars = light
        }
    }

    fun setPointerIconType(type: Int) {
        runOnUiThread {
            val icon = try {
                PointerIcon.getSystemIcon(this, type)
            } catch (_: IllegalArgumentException) {
                PointerIcon.getSystemIcon(this, PointerIcon.TYPE_ARROW)
            }
            window.decorView.pointerIcon = icon
            findViewById<View>(android.R.id.content)?.pointerIcon = icon
            mSurfaceView?.pointerIcon = icon
        }
    }

    fun getFontScale(): Float {
        return resources.configuration.fontScale
    }

    fun isReduceMotion(): Boolean {
        return try {
            Settings.Global.getFloat(contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1.0f) == 0.0f
        } catch (_: Exception) {
            false
        }
    }

    fun getWindowWidthPx(): Int {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            windowManager.currentWindowMetrics.bounds.width()
        } else {
            @Suppress("DEPRECATION")
            resources.displayMetrics.widthPixels
        }
    }

    fun getWindowHeightPx(): Int {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            windowManager.currentWindowMetrics.bounds.height()
        } else {
            @Suppress("DEPRECATION")
            resources.displayMetrics.heightPixels
        }
    }

    // -----------------------------------------------------------------------
    // Native callbacks exported by `apps/loopcraft-android/src/bridge.rs`
    // -----------------------------------------------------------------------

    private external fun nativeSetInsets(left: Int, top: Int, right: Int, bottom: Int, imeBottom: Int)
    private external fun nativeOnBackPressed()
    private external fun nativeOnPause()
    private external fun nativeOnResume()
    private external fun nativeOnAudioFocusChanged(paused: Boolean)
    private external fun nativeOnActivityResult(
        requestId: Int,
        localPath: String?,
        safUri: String?,
        isTree: Boolean,
    )
    private external fun nativeOnOpenIntent(localPath: String, safUri: String)
    private external fun nativeOnMouseEvent(
        action: Int,
        x: Float,
        y: Float,
        actionButton: Int,
        buttonState: Int,
        scrollX: Float,
        scrollY: Float,
        metaState: Int,
    )

    companion object {
        private const val TAG = "LoopCraft"
        private const val MODE_OPEN_DOCUMENT = 0
        private const val MODE_CREATE_DOCUMENT = 1
        private const val MODE_OPEN_DOCUMENT_TREE = 2
        private const val MODE_ADD_FOLDER = 3

        init {
            System.loadLibrary("loopcraft_android")
        }
    }
}
