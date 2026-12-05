package livechat.share

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.TextView
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import livechat.share.core.ApiResult
import livechat.share.core.DeviceNames
import livechat.share.core.IngestClient
import livechat.share.core.PairingInput
import livechat.share.core.PairingLink
import java.util.concurrent.Executors

/** The only screen: pair the phone, see where it sends, unpair it. */
class MainActivity : Activity() {
    private val background = Executors.newSingleThreadExecutor()
    private lateinit var store: PairingStore

    private lateinit var status: TextView
    private lateinit var help: TextView
    private lateinit var message: TextView
    private lateinit var server: EditText
    private lateinit var code: EditText
    private lateinit var pair: Button
    private lateinit var scan: Button
    private lateinit var unpair: Button
    private lateinit var update: Button

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        store = PairingStore(this)

        status = findViewById(R.id.status)
        help = findViewById(R.id.help)
        message = findViewById(R.id.message)
        server = findViewById(R.id.server)
        code = findViewById(R.id.code)
        pair = findViewById(R.id.pair)
        scan = findViewById(R.id.scan)
        unpair = findViewById(R.id.unpair)
        update = findViewById(R.id.update)
        findViewById<TextView>(R.id.version).text = getString(R.string.version_label, BuildConfig.VERSION_NAME)

        scan.setOnClickListener { scanQrCode() }
        pair.setOnClickListener { pairFromFields() }
        unpair.setOnClickListener {
            store.clear()
            message.text = ""
            render()
        }

        render()
        if (savedInstanceState == null) handleLink(intent)
        checkForUpdate()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleLink(intent)
    }

    override fun onDestroy() {
        background.shutdown()
        super.onDestroy()
    }

    private fun render() {
        val info = store.info()
        status.text =
            when {
                info == null -> getString(R.string.status_not_paired)
                info.authorName == null -> getString(R.string.status_paired, info.server)
                else -> getString(R.string.status_paired_as, info.server, info.authorName)
            }
        help.setText(if (info == null) R.string.help_not_paired else R.string.help_paired)
        unpair.visibility = if (info == null) View.GONE else View.VISIBLE
    }

    /** A pairing link opened from a camera app (`livechat://pair?…`). */
    private fun handleLink(intent: Intent?) {
        val data = intent?.takeIf { it.action == Intent.ACTION_VIEW }?.dataString ?: return
        pairWith(PairingLink.parse(data))
    }

    private fun scanQrCode() {
        val options = GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build()
        GmsBarcodeScanning
            .getClient(this, options)
            .startScan()
            .addOnSuccessListener { barcode -> pairWith(PairingLink.parse(barcode.rawValue)) }
            .addOnFailureListener { message.setText(R.string.error_scanner_unavailable) }
    }

    private fun pairFromFields() {
        val address = PairingInput.server(server.text.toString())
        val typedCode = PairingInput.code(code.text.toString())
        when {
            address == null -> message.setText(R.string.error_bad_server)
            typedCode == null -> message.setText(R.string.error_bad_code)
            else -> pairWith(PairingLink(address, typedCode))
        }
    }

    private fun pairWith(link: PairingLink?) {
        if (link == null) {
            message.setText(R.string.error_bad_qr)
            return
        }
        setBusy(true)
        message.setText(R.string.pairing_in_progress)
        val deviceName = DeviceNames.build(Build.MODEL, store.installId())
        background.execute {
            val result = IngestClient().pair(link.server, link.code, deviceName)
            runOnUiThread {
                if (isDestroyed) return@runOnUiThread
                setBusy(false)
                when (result) {
                    is ApiResult.Ok -> {
                        store.save(result.value)
                        code.text.clear()
                        message.setText(R.string.pairing_done)
                        render()
                        askForNotifications()
                    }

                    is ApiResult.Err -> {
                        message.text = result.failure.message
                    }
                }
            }
        }
    }

    private fun setBusy(busy: Boolean) {
        pair.isEnabled = !busy
        scan.isEnabled = !busy
    }

    /** Failures are told in a notification: ask for the right once the phone is paired. */
    private fun askForNotifications() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
    }

    private fun checkForUpdate() {
        background.execute {
            val manifest = UpdateChecker().check() ?: return@execute
            runOnUiThread {
                if (isDestroyed) return@runOnUiThread
                update.text = getString(R.string.action_update, manifest.version.toString())
                update.visibility = View.VISIBLE
                update.setOnClickListener { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(manifest.apkUrl))) }
            }
        }
    }
}
