import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// One membership on the main actor. Retain it through reconnects and call
/// leave() on exit. Invoke client controls on the same actor.
@available(iOS 14, macOS 11, *)
@MainActor
public final class WebSocketRoom {
    public let client: RoomClient
    private let onError: (Error) -> Void
    private var timer: DispatchSourceTimer?

    public init(server: String, origin: String, room: String, clientId: ClientId,
                joinToken: Data? = nil, player: PlayerAdapter, onError: @escaping (Error) -> Void) throws {
        let transport = try RoomSocket(server: server, origin: origin)
        client = try RoomClient(room: room, clientId: clientId, joinToken: joinToken,
                                transport: transport, player: player)
        self.onError = onError
        transport.owner = self
    }

    public func start() throws {
        try client.start()
        let source = DispatchSource.makeTimerSource(queue: .main)
        source.schedule(deadline: .now(), repeating: .milliseconds(50))
        source.setEventHandler { [weak self] in
            MainActor.assumeIsolated { self?.drive { try $0.tick() } }
        }
        timer = source
        source.resume()
    }

    public func leave() throws {
        try client.leave()
        timer?.cancel()
        timer = nil
    }

    fileprivate func drive(_ action: (RoomClient) throws -> Void) {
        do { try action(client) } catch { onError(error) }
        if (try? client.status()) == .closed {
            timer?.cancel()
            timer = nil
        }
    }

    deinit {
        timer?.cancel()
        // The final reference may be released away from the main actor.
        let active = client
        DispatchQueue.main.async { try? active.leave() }
    }
}

// Only the main queue touches mutable state. Delegate callbacks are posted to
// that queue and checked against the exact task that emitted the event.
@available(iOS 14, macOS 11, *)
private final class RoomSocket: NSObject, RoomTransport, URLSessionWebSocketDelegate, @unchecked Sendable {
    weak var owner: WebSocketRoom?
    private let server: URL
    private let origin: String
    private var connection: UInt64 = 0
    private var session: URLSession?
    private var task: URLSessionWebSocketTask?
    private var outbox: [Data] = []

    init(server: String, origin: String) throws {
        self.server = try Self.authority(server, scheme: "wss")
        _ = try Self.authority(origin, scheme: "https")
        self.origin = origin
    }

    private static func authority(_ raw: String, scheme: String) throws -> URL {
        guard raw.utf8.allSatisfy({ (33...126).contains($0) }), !raw.contains("%"),
              !raw.contains("\\"), !raw.hasSuffix(":"),
              let parts = URLComponents(string: raw), parts.scheme == scheme,
              let host = parts.host, !host.isEmpty, parts.user == nil, parts.password == nil,
              parts.path.isEmpty, parts.query == nil, parts.fragment == nil,
              (1...65535).contains(parts.port ?? 443),
              let url = parts.url, url.absoluteString == raw else { throw URLError(.badURL) }
        return url
    }

    func connect(connection: UInt64, path: String) {
        dispatchPrecondition(condition: .onQueue(.main))
        self.connection = connection
        // The protocol driver supplies an absolute, lowercase-hex room path.
        guard path.hasPrefix("/rooms/"), let url = URL(string: server.absoluteString + path) else {
            DispatchQueue.main.async { [weak self] in
                self?.owner?.drive { try $0.disconnected(connection: connection, code: 1002) }
            }
            return
        }
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpAdditionalHeaders = ["Origin": origin]
        configuration.httpShouldSetCookies = false
        configuration.urlCredentialStorage = nil
        let session = URLSession(configuration: configuration, delegate: self, delegateQueue: .main)
        let socket = session.webSocketTask(with: url, protocols: ["lmp.v0"])
        socket.maximumMessageSize = Int(maxEnvelopeSize())
        self.session = session
        task = socket
        socket.resume()
    }

    func send(connection: UInt64, frame: Data) -> Bool {
        dispatchPrecondition(condition: .onQueue(.main))
        guard let socket = task, self.connection == connection, outbox.count < 16,
              frame.count <= Int(maxEnvelopeSize()) else { return false }
        outbox.append(frame)
        if outbox.count == 1 { writeNext(socket) }
        return true
    }

    private func writeNext(_ socket: URLSessionWebSocketTask) {
        guard let data = outbox.first else { return }
        socket.send(.data(data)) { [weak self] error in
            DispatchQueue.main.async { [weak self] in
                guard let self, self.task === socket else { return }
                guard error == nil else { self.failed(socket, error); return }
                self.outbox.removeFirst()
                self.writeNext(socket)
            }
        }
    }

    func close(connection: UInt64, leave: Bool) {
        dispatchPrecondition(condition: .onQueue(.main))
        guard self.connection == connection, let socket = task else { return }
        task = nil
        outbox.removeAll()
        if leave {
            socket.cancel(with: .normalClosure, reason: nil)
            session?.finishTasksAndInvalidate()
        } else {
            session?.invalidateAndCancel()
        }
        session = nil
    }

    @MainActor
    private func disconnected(_ socket: URLSessionWebSocketTask, code: UInt16? = nil) {
        guard task === socket else { return }
        let peer = UInt16(exactly: socket.closeCode.rawValue) ?? 0
        let reason = code ?? (peer > 0 ? peer : 1006)
        close(connection: connection, leave: false)
        owner?.drive { try $0.disconnected(connection: connection, code: reason) }
    }

    @MainActor
    private func failed(_ socket: URLSessionWebSocketTask, _ error: Error?) {
        // A retry cannot repair a rejected certificate or negotiation error.
        let status = (socket.response as? HTTPURLResponse)?.statusCode
        let rejected = status.map { (300..<500).contains($0) && $0 != 408 && $0 != 429 } ?? false
        let retryable = status.map { $0 == 408 || $0 == 429 || (500...599).contains($0) } ?? false
        switch (error as? URLError)?.code {
        case .badServerResponse where retryable:
            disconnected(socket, code: 1006)
        case .secureConnectionFailed, .serverCertificateHasBadDate, .serverCertificateUntrusted,
             .serverCertificateHasUnknownRoot, .serverCertificateNotYetValid, .clientCertificateRejected,
             .clientCertificateRequired, .appTransportSecurityRequiresSecureConnection,
             .dataLengthExceedsMaximum, .badServerResponse, .httpTooManyRedirects:
            disconnected(socket, code: 1002)
        default:
            disconnected(socket, code: rejected ? 1002 : nil)
        }
    }

    private func readNext(_ socket: URLSessionWebSocketTask) {
        socket.receive { [weak self] result in
            DispatchQueue.main.async { [weak self] in
                guard let self, self.task === socket else { return }
                switch result {
                case .success(.data(let data)) where data.count <= Int(maxEnvelopeSize()):
                    self.owner?.drive { try $0.receive(connection: self.connection, frame: data) }
                    if self.task === socket { self.readNext(socket) }
                case .success:
                    self.disconnected(socket, code: 1002)
                case .failure(let error):
                    self.failed(socket, error)
                }
            }
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
        if let socket = task as? URLSessionWebSocketTask {
            DispatchQueue.main.async { [weak self] in self?.disconnected(socket, code: 1002) }
        }
    }

    func urlSession(_ session: URLSession, webSocketTask socket: URLSessionWebSocketTask,
                    didOpenWithProtocol negotiated: String?) {
        DispatchQueue.main.async { [weak self] in
            guard let self, self.task === socket else { return }
            guard negotiated == "lmp.v0" else { self.disconnected(socket, code: 1002); return }
            self.owner?.drive { try $0.opened(connection: self.connection) }
            if self.task === socket { self.readNext(socket) }
        }
    }

    func urlSession(_ session: URLSession, webSocketTask socket: URLSessionWebSocketTask,
                    didCloseWith code: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        DispatchQueue.main.async { [weak self] in
            self?.disconnected(socket, code: UInt16(exactly: code.rawValue))
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let socket = task as? URLSessionWebSocketTask else { return }
        DispatchQueue.main.async { [weak self] in self?.failed(socket, error) }
    }
}
