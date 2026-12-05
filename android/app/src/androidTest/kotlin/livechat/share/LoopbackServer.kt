package livechat.share

import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/** A minimal HTTP server on the loopback address of the device: the stand-in for lc-server. */
class LoopbackServer : AutoCloseable {
    class Request(
        val method: String,
        val target: String,
        val headers: Map<String, String>,
        val body: ByteArray,
    )

    private val socket = ServerSocket(0, 16, InetAddress.getByName("127.0.0.1"))
    private val replies = ConcurrentLinkedQueue<Pair<Int, String>>()
    private val received = LinkedBlockingQueue<Request>()

    val baseUrl: String get() = "http://127.0.0.1:${socket.localPort}"

    init {
        thread(name = "loopback-server", isDaemon = true) {
            while (!socket.isClosed) {
                val client =
                    try {
                        socket.accept()
                    } catch (_: Exception) {
                        break
                    }
                thread(isDaemon = true) { client.use(::serve) }
            }
        }
    }

    fun reply(
        status: Int,
        body: String,
    ) {
        replies += status to body
    }

    /** The next request the app sent, or null after [timeoutMs]. */
    fun take(timeoutMs: Long = 20_000): Request? = received.poll(timeoutMs, TimeUnit.MILLISECONDS)

    override fun close() = socket.close()

    private fun serve(client: Socket) {
        val input = client.getInputStream()
        val head = readHead(input).lines()
        val (method, target) = head.first().split(' ')
        val headers =
            head
                .drop(1)
                .filter { ':' in it }
                .associate { it.substringBefore(':').trim().lowercase() to it.substringAfter(':').trim() }
        val body = ByteArray(headers["content-length"]?.toInt() ?: 0)
        var read = 0
        while (read < body.size) {
            val count = input.read(body, read, body.size - read)
            if (count == -1) break
            read += count
        }
        received += Request(method, target, headers, body)
        val (status, text) = replies.poll() ?: (500 to """{"error":"no_reply_queued"}""")
        val bytes = text.toByteArray()
        val response = "HTTP/1.1 $status X\r\nContent-Type: application/json\r\nContent-Length: ${bytes.size}\r\nConnection: close\r\n\r\n"
        client.getOutputStream().apply {
            write(response.toByteArray())
            write(bytes)
            flush()
        }
    }

    private fun readHead(input: InputStream): String {
        val out = ByteArrayOutputStream()
        while (!out.toString("ISO-8859-1").endsWith("\r\n\r\n")) {
            val byte = input.read()
            if (byte == -1) break
            out.write(byte)
        }
        return out.toString("ISO-8859-1").trim()
    }
}
