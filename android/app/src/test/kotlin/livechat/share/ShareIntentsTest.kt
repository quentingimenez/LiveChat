package livechat.share

import android.content.ComponentName
import android.content.Intent
import android.net.Uri
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import kotlin.test.assertEquals
import kotlin.test.assertIs

// Protects the reading of what other apps put in a share: which part is sent,
// and what is refused before anything leaves the phone.
@RunWith(RobolectricTestRunner::class)
class ShareIntentsTest {
    private fun send(
        type: String,
        build: Intent.() -> Unit,
    ) = Intent(Intent.ACTION_SEND).setType(type).apply(build)

    @Test
    fun `shared text gives the link it contains`() {
        val intent =
            send("text/plain") {
                putExtra(Intent.EXTRA_TEXT, "Regarde ! https://vm.tiktok.com/ZNabc/ trop bien")
                putExtra(Intent.EXTRA_SUBJECT, "Une vidéo")
            }
        assertEquals(Shared.Link("https://vm.tiktok.com/ZNabc/"), ShareIntents.read(intent))
    }

    @Test
    fun `text without a link is told apart from an empty share`() {
        assertEquals(Shared.NoLink, ShareIntents.read(send("text/plain") { putExtra(Intent.EXTRA_TEXT, "bonjour") }))
        assertEquals(Shared.Nothing, ShareIntents.read(send("text/plain") { putExtra(Intent.EXTRA_TEXT, "   ") }))
        assertEquals(Shared.Nothing, ShareIntents.read(send("text/plain") {}))
    }

    @Test
    fun `a shared file wins over the text that comes with it`() {
        val uri = Uri.parse("content://media/external/video/media/42")
        val intent =
            send("video/mp4") {
                putExtra(Intent.EXTRA_STREAM, uri)
                putExtra(Intent.EXTRA_TEXT, "https://a.example/x")
            }
        assertEquals(Shared.Files(listOf(Shared.Files.Item(uri, "video/mp4"))), ShareIntents.read(intent))
    }

    @Test
    fun `several files are all taken up to the limit`() {
        val uris = (1..25).map { Uri.parse("content://media/external/images/media/$it") }
        val intent = Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*").putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(uris))
        val files = assertIs<Shared.Files>(ShareIntents.read(intent))
        assertEquals(uris.take(ShareIntents.MAX_FILES), files.items.map { it.uri })
        assertEquals(20, ShareIntents.MAX_FILES)
        assertEquals(setOf("image/*"), files.items.map { it.mimeType }.toSet())
    }

    @Test
    fun `a path that is not a content uri is never read`() {
        val private = Uri.parse("file:///data/data/io.github.quentingimenez.livechat/shared_prefs/pairing.xml")
        assertEquals(Shared.Nothing, ShareIntents.read(send("text/xml") { putExtra(Intent.EXTRA_STREAM, private) }))
        val mixed = arrayListOf(private, Uri.parse("content://media/1"), Uri.parse("https://a.example/x.png"))
        val intent = Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*").putParcelableArrayListExtra(Intent.EXTRA_STREAM, mixed)
        assertEquals(listOf(Uri.parse("content://media/1")), assertIs<Shared.Files>(ShareIntents.read(intent)).items.map { it.uri })
    }

    @Test
    fun `anything else than a share gives nothing`() {
        assertEquals(Shared.Nothing, ShareIntents.read(Intent(Intent.ACTION_VIEW, Uri.parse("https://a.example"))))
        assertEquals(Shared.Nothing, ShareIntents.read(Intent()))
        assertEquals(Shared.Nothing, ShareIntents.read(Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*")))
    }

    @Test
    fun `each entry of the share sheet has its target`() {
        val pkg = "io.github.quentingimenez.livechat"
        assertEquals(ShareTarget.PLAY, ShareTarget.of(ComponentName(pkg, "livechat.share.SharePlay")))
        assertEquals(ShareTarget.BOARD, ShareTarget.of(ComponentName(pkg, "livechat.share.ShareBoard")))
        assertEquals(ShareTarget.PLAY, ShareTarget.of(null))
        assertEquals(false, ShareTarget.PLAY.saveToBoard)
        assertEquals(true, ShareTarget.BOARD.saveToBoard)
    }
}
