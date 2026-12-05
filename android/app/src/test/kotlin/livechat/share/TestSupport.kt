package livechat.share

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import androidx.test.core.app.ApplicationProvider
import livechat.share.core.Credentials
import livechat.share.core.Pairing
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
import java.io.File
import java.io.FileNotFoundException
import java.util.concurrent.ConcurrentHashMap

/** Stands in for the Android Keystore, which the JVM tests do not have. Reversible on purpose. */
object PlainCipher : TokenCipher {
    override fun encrypt(plain: String): String = "sealed:" + plain.reversed()

    override fun decrypt(stored: String): String? = if (stored.startsWith("sealed:")) stored.removePrefix("sealed:").reversed() else null
}

val app: Application get() = ApplicationProvider.getApplicationContext()

fun useTestCipher() {
    Dependencies.cipher = { PlainCipher }
}

fun pairWith(
    server: String,
    token: String = "tok-123",
) {
    PairingStore(app).save(Pairing(Credentials(server, token), "Android - test - 000000", "Zoé"))
}

/** Another app's content provider: the files it shares, with their name, size and type. */
class MediaTestProvider : ContentProvider() {
    class Media(
        val bytes: ByteArray,
        val mimeType: String?,
    )

    override fun onCreate(): Boolean = true

    override fun getType(uri: Uri): String? = media[uri.lastPathSegment]?.mimeType

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor {
        val cursor = MatrixCursor(arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE))
        media[uri.lastPathSegment]?.let { cursor.addRow(arrayOf<Any?>(uri.lastPathSegment, it.bytes.size.toLong())) }
        return cursor
    }

    override fun openFile(
        uri: Uri,
        mode: String,
    ): ParcelFileDescriptor {
        val name = uri.lastPathSegment
        val found = media[name] ?: throw FileNotFoundException("no such media: $uri")
        val folder = File(context!!.cacheDir, "media-test-provider").apply { mkdirs() }
        val file = File(folder, name!!).apply { writeBytes(found.bytes) }
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun insert(
        uri: Uri,
        values: ContentValues?,
    ): Uri? = null

    override fun delete(
        uri: Uri,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    companion object {
        const val AUTHORITY = "media.test"
        val media = ConcurrentHashMap<String, Media>()
    }
}

private fun mediaUri(name: String): Uri {
    if (app.contentResolver.acquireContentProviderClient(MediaTestProvider.AUTHORITY) == null) {
        Robolectric.setupContentProvider(MediaTestProvider::class.java, MediaTestProvider.AUTHORITY)
    }
    return Uri.parse("content://${MediaTestProvider.AUTHORITY}/$name")
}

/** Makes a content URI that the resolver can open, like a file another app shares. */
fun sharedFile(
    name: String,
    bytes: ByteArray,
    mimeType: String? = null,
): Uri {
    MediaTestProvider.media[name] = MediaTestProvider.Media(bytes, mimeType)
    return mediaUri(name)
}

/** A content URI of the same provider that names no file: opening it fails. */
fun missingFile(): Uri {
    MediaTestProvider.media.remove("missing")
    return mediaUri("missing")
}

fun idleMain() = shadowOf(Looper.getMainLooper()).idle()

/** Waits for work done on another thread, running the main looper meanwhile. */
fun waitUntil(
    timeoutMs: Long = 5_000,
    condition: () -> Boolean,
) {
    val deadline = System.currentTimeMillis() + timeoutMs
    while (!condition()) {
        check(System.currentTimeMillis() < deadline) { "condition not met in $timeoutMs ms" }
        idleMain()
        Thread.sleep(10)
    }
    idleMain()
}
