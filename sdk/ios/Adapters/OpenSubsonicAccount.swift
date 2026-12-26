#if canImport(AVFoundation)
import AVFoundation
import Foundation
import ObjectiveC
import UniformTypeIdentifiers

/// One trusted music library and one local account. The room sees only Content.
/// The server must support API-key authentication and form-encoded POST.
@available(iOS 14, macOS 11, *)
public final class OpenSubsonicAccount {
    private let endpoint: URL
    private let provider: String
    private let key: String
    private let protocols: [URLProtocol.Type]

    /// Custom protocol classes can read credentials. Supply only trusted code,
    /// for example a private test service in an integration test.
    public init(server: String, library: String, apiKey: String,
                protocolClasses: [URLProtocol.Type] = []) throws {
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-")
        guard (1...64).contains(library.utf8.count), library != ".", library != "..",
              library.unicodeScalars.allSatisfy(allowed.contains),
              !apiKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              let base = URLComponents(string: server), base.scheme == "https",
              let host = base.host, !host.isEmpty, (1...65535).contains(base.port ?? 443),
              base.user == nil, base.password == nil, base.query == nil, base.fragment == nil,
              !server.contains("\\"), let url = base.url, url.absoluteString == server else {
            throw URLError(.badURL)
        }
        endpoint = url.appendingPathComponent("rest")
        provider = "opensubsonic:\(library)"
        key = apiKey
        protocols = protocolClasses
    }

    public func reference(songID: String) throws -> Content {
        guard !songID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw URLError(.badURL)
        }
        return Content(provider: provider, id: songID, durationHint: nil, fingerprint: nil)
    }

    /// Returns immediately. Recheck access with getSong before loading any bytes.
    /// Each item has an isolated resource loader, including repeated queue entries.
    public func item(for track: Content) -> AVPlayerItem? {
        guard track.provider == provider, track.fingerprint == nil,
              !track.id.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              let url = URL(string: "listenmesh-audio://stream/\(UUID().uuidString)") else { return nil }
        let asset = AVURLAsset(url: url)
        let loader = SongLoader(account: self, id: track.id, url: url)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.httpCookieStorage = nil
        configuration.urlCredentialStorage = nil
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = 15
        if !protocols.isEmpty { configuration.protocolClasses = protocols }
        // AVFoundation can synchronously wait for asset metadata on the
        // playback thread. Serialize both delegates away from that thread.
        let io = DispatchQueue(label: "org.listenmesh.stream")
        let callbacks = OperationQueue()
        callbacks.maxConcurrentOperationCount = 1
        callbacks.underlyingQueue = io
        let session = URLSession(configuration: configuration, delegate: loader, delegateQueue: callbacks)
        loader.session = session
        asset.resourceLoader.setDelegate(loader, queue: io)
        let item = AVPlayerItem(asset: asset)
        // AVAssetResourceLoader holds its delegate weakly. The item owns the
        // lifetime of the session, which retains the delegate until invalidated.
        objc_setAssociatedObject(item, SongSession.key, SongSession(session, loader, io),
                                 .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
        return item
    }

    fileprivate func request(_ method: String, id: String) -> URLRequest {
        let safe = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~")
        var request = URLRequest(url: endpoint.appendingPathComponent("\(method).view"))
        request.httpMethod = "POST"
        request.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        request.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        let fields = ["c=ListenMesh", "v=1.16.1", "f=json",
                      "apiKey=" + (key.addingPercentEncoding(withAllowedCharacters: safe) ?? ""),
                      "id=" + (id.addingPercentEncoding(withAllowedCharacters: safe) ?? "")]
        let body = fields.joined(separator: "&") + (method == "stream" ? "&format=raw" : "")
        request.httpBody = Data(body.utf8)
        return request
    }
}

@available(iOS 14, macOS 11, *)
private final class SongSession {
    private final class Key: Sendable {}
    private static let identity = Key()
    static var key: UnsafeRawPointer { UnsafeRawPointer(Unmanaged.passUnretained(identity).toOpaque()) }
    private let session: URLSession
    private let loader: SongLoader
    private let io: DispatchQueue

    init(_ session: URLSession, _ loader: SongLoader, _ io: DispatchQueue) {
        self.session = session
        self.loader = loader
        self.io = io
    }

    func cancel() {
        // A queued resource request must never create tasks on an invalid session.
        io.async { [loader, session] in loader.stop(session) }
    }

    deinit { cancel() }
}

@available(iOS 14, macOS 11, *)
extension AVPlayerItem {
    // AVFoundation may keep a detached item alive while waiting for headers.
    // Only close transfers that this SDK owns. Leave app-supplied items alone.
    func cancelListenMeshStream() {
        (objc_getAssociatedObject(self, SongSession.key) as? SongSession)?.cancel()
    }
}

@available(iOS 14, macOS 11, *)
private final class SongRead {
    let request: AVAssetResourceLoadingRequest
    let start: Int64
    var end: Int64
    var cursor: Int64 = 0

    init?(_ request: AVAssetResourceLoadingRequest) {
        self.request = request
        if let data = request.dataRequest {
            start = max(data.requestedOffset, data.currentOffset)
            let (limit, overflow) = data.requestedOffset.addingReportingOverflow(Int64(data.requestedLength))
            guard data.requestedOffset >= 0, data.requestsAllDataToEndOfResource || (!overflow && limit > start) else {
                return nil
            }
            end = data.requestsAllDataToEndOfResource ? .max : limit
        } else {
            guard request.contentInformationRequest != nil else { return nil }
            start = 0
            end = 1
        }
    }

    // Validate the returned interval before exposing bytes to the decoder. A
    // server ignoring Range may send the full file, so discard its prefix.
    func accept(_ http: HTTPURLResponse) -> Int64? {
        guard (http.value(forHTTPHeaderField: "Content-Encoding") ?? "identity").lowercased() == "identity"
        else { return nil }
        let size: Int64
        switch http.statusCode {
        case 200:
            guard http.value(forHTTPHeaderField: "Content-Range") == nil else { return nil }
            size = http.expectedContentLength
        case 206:
            guard let range = http.value(forHTTPHeaderField: "Content-Range"),
                  let total = Int64(range.split(separator: "/").last ?? ""), total > start else { return nil }
            size = total
            let limit = min(end, size)
            guard range == "bytes \(start)-\(limit - 1)/\(size)",
                  http.expectedContentLength < 0 || http.expectedContentLength == limit - start else { return nil }
            cursor = start
        default:
            return nil
        }
        guard size > start else { return nil }
        end = min(end, size)
        return size
    }

    func receive(_ data: Data) -> Bool {
        let count = min(Int64(data.count), end - cursor)
        let skip = max(0, start - cursor)
        if count > skip {
            request.dataRequest?.respond(with: data.dropFirst(Int(skip)).prefix(Int(count - skip)))
        }
        cursor += count
        return cursor == end
    }
}

// Both delegates use the same serial I/O queue. A cancelled task is removed before
// cancellation, so late responses cannot finish a replacement request.
@available(iOS 14, macOS 11, *)
private final class SongLoader: NSObject, AVAssetResourceLoaderDelegate, URLSessionDataDelegate, @unchecked Sendable {
    private let account: OpenSubsonicAccount
    private let id: String
    private let url: URL
    weak var session: URLSession?
    private var metadata = Data()
    private var lookup: URLSessionDataTask?
    private var waiting = [AVAssetResourceLoadingRequest]()
    private var reads = [URLSessionTask: SongRead]()
    private var authorized = false
    private var size: Int64?
    private var suffix: String?

    init(account: OpenSubsonicAccount, id: String, url: URL) {
        self.account = account
        self.id = id
        self.url = url
    }

    func stop(_ active: URLSession) {
        guard session === active else { return }
        session = nil
        lookup = nil
        let pending = waiting + reads.values.map { $0.request }
        waiting.removeAll()
        reads.removeAll()
        active.invalidateAndCancel()
        for request in pending where !request.isCancelled && !request.isFinished {
            request.finishLoading(with: URLError(.cancelled))
        }
    }

    func resourceLoader(_ loader: AVAssetResourceLoader,
                        shouldWaitForLoadingOfRequestedResource request: AVAssetResourceLoadingRequest) -> Bool {
        guard let session, request.request.url == url else { return false }
        if authorized {
            stream(request, session)
        } else {
            waiting.append(request)
            if lookup == nil {
                lookup = session.dataTask(with: account.request("getSong", id: id))
                lookup?.resume()
            }
        }
        return true
    }

    func resourceLoader(_ loader: AVAssetResourceLoader, didCancel request: AVAssetResourceLoadingRequest) {
        waiting.removeAll { $0 === request }
        if waiting.isEmpty, let task = lookup {
            lookup = nil
            metadata.removeAll()
            task.cancel()
        }
        if let task = reads.first(where: { $0.value.request === request })?.key {
            reads.removeValue(forKey: task)
            task.cancel()
        }
    }

    private func stream(_ request: AVAssetResourceLoadingRequest, _ session: URLSession) {
        guard let read = SongRead(request) else {
            request.finishLoading(with: URLError(.badServerResponse))
            return
        }
        if let size, read.start >= size {
            request.finishLoading()
            return
        }
        var post = account.request("stream", id: id)
        let upper = read.end == .max ? "" : String(read.end - 1)
        post.setValue("bytes=\(read.start)-\(upper)", forHTTPHeaderField: "Range")
        let task = session.dataTask(with: post)
        reads[task] = read
        task.resume()
    }

    private func finish(_ task: URLSessionTask) {
        guard let read = reads.removeValue(forKey: task) else { return }
        read.request.finishLoading()
        task.cancel()
    }

    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
    }

    func urlSession(_ session: URLSession, dataTask task: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping @Sendable (URLSession.ResponseDisposition) -> Void) {
        guard let http = response as? HTTPURLResponse else { return completionHandler(.cancel) }
        if task === lookup {
            return completionHandler(http.statusCode == 200 && http.expectedContentLength <= 524_288 ? .allow : .cancel)
        }
        guard let read = reads[task], let length = read.accept(http), size == nil || size == length,
              let mime = http.mimeType?.lowercased(),
              mime.hasPrefix("audio/") || mime == "application/octet-stream" || mime == "application/ogg"
        else { return completionHandler(.cancel) }
        size = length
        if let info = read.request.contentInformationRequest {
            let type = UTType(mimeType: mime, conformingTo: .audio)
            let fallback = suffix.flatMap { UTType(filenameExtension: $0, conformingTo: .audio) }
            guard let audio = type?.isDeclared == true ? type : fallback else { return completionHandler(.cancel) }
            info.contentType = audio.identifier
            info.contentLength = length
            info.isByteRangeAccessSupported = true
            // A combined metadata and range probe is still a data request.
            // Finishing it with no bytes can leave AVPlayer waiting at zero.
            if read.request.dataRequest == nil {
                completionHandler(.cancel)
                finish(task)
                return
            }
        }
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask task: URLSessionDataTask, didReceive data: Data) {
        if task === lookup {
            guard data.count <= 524_288 - metadata.count else {
                metadata.removeAll()
                task.cancel()
                return
            }
            metadata.append(data)
        } else if let read = reads[task], read.receive(data) {
            finish(task)
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        if task === lookup {
            lookup = nil
            let requests = waiting
            waiting.removeAll()
            defer { metadata.removeAll() }
            guard error == nil, let root = try? JSONSerialization.jsonObject(with: metadata) as? [String: Any],
                  let response = root["subsonic-response"] as? [String: Any], response["status"] as? String == "ok",
                  let song = response["song"] as? [String: Any], let returned = song["id"] as? String,
                  returned.utf8.elementsEqual(id.utf8) else {
                for request in requests { request.finishLoading(with: URLError(.noPermissionsToReadFile)) }
                return
            }
            authorized = true
            suffix = song["suffix"] as? String
            for request in requests { stream(request, session) }
        } else if let read = reads.removeValue(forKey: task) {
            // Remaining tasks were rejected, failed or ended short. Do not
            // forward the server's body, headers or URL to playback observers.
            read.request.finishLoading(with: URLError(.badServerResponse))
        }
    }
}
#endif
