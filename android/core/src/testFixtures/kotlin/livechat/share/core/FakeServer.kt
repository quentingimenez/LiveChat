package livechat.share.core

import com.sun.net.httpserver.HttpServer
import java.net.InetAddress
import java.net.InetSocketAddress
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CopyOnWriteArrayList

/** A local stand-in for lc-server, bound to the loopback address only. */
class FakeServer : AutoCloseable {
    class Request(
        val method: String,
        val target: String,
        val headers: Map<String, String>,
        val body: ByteArray,
    ) {
        val text: String get() = String(body, Charsets.UTF_8)
    }

    class Reply(
        val status: Int,
        val body: String = "",
        val headers: Map<String, String> = emptyMap(),
        val delayMs: Long = 0,
    )

    val requests = CopyOnWriteArrayList<Request>()
    private val replies = ConcurrentLinkedQueue<Reply>()
    private val server = HttpServer.create(InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0)

    val baseUrl: String get() = "http://127.0.0.1:${server.address.port}"

    init {
        server.createContext("/") { exchange ->
            val headers = exchange.requestHeaders.entries.associate { it.key.lowercase() to it.value.first() }
            val body = exchange.requestBody.readBytes()
            requests += Request(exchange.requestMethod, exchange.requestURI.toString(), headers, body)
            val reply = replies.poll() ?: Reply(500, """{"error":"no_reply_queued"}""")
            val bytes = reply.body.toByteArray(Charsets.UTF_8)
            if (reply.delayMs > 0) Thread.sleep(reply.delayMs)
            reply.headers.forEach { (name, value) -> exchange.responseHeaders.add(name, value) }
            exchange.sendResponseHeaders(reply.status, if (bytes.isEmpty()) -1 else bytes.size.toLong())
            if (bytes.isNotEmpty()) exchange.responseBody.use { it.write(bytes) }
            exchange.close()
        }
        server.start()
    }

    fun reply(
        status: Int,
        body: String = "",
        headers: Map<String, String> = emptyMap(),
        delayMs: Long = 0,
    ) {
        replies += Reply(status, body, headers, delayMs)
    }

    override fun close() = server.stop(0)
}
