import UIKit
import WebKit
import AVFoundation
import MediaPlayer
import MusicRadarCore

/// 弱引用转发，避免 WKUserContentController 强持有 ViewController 形成环。
private final class WeakScriptHandler: NSObject, WKScriptMessageHandler {
    weak var delegate: WKScriptMessageHandler?
    init(_ delegate: WKScriptMessageHandler) { self.delegate = delegate }
    func userContentController(_ uc: WKUserContentController, didReceive message: WKScriptMessage) {
        delegate?.userContentController(uc, didReceive: message)
    }
}

final class ViewController: UIViewController, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler {
    private let port: UInt16
    override var preferredStatusBarStyle: UIStatusBarStyle { .lightContent }
    private var webView: WKWebView!
    private lazy var songDownloads = SongDownloadCoordinator(presenter: self)
    private var downloadPage = 0

    /// 原生落盘镜像：个人歌单 / 续播书签 / 导入歌单引用。
    /// WKWebView 的 localStorage 在 iOS 上进程被杀时不可靠落盘，故用此文件做权威副本。
    private let store = PersistentKeyValueStore()
    private static let syncKeys = ["mr.personal.v1", "mr.personal.resume.v1", "mr.playlists"]

    // 锁屏 / 控制中心 / 耳机键
    private var remoteConfigured = false
    private var artworkCache: [String: MPMediaItemArtwork] = [:]
    private var artworkLoading: Set<String> = []

    init(port: UInt16) {
        self.port = port
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    override func viewDidLoad() {
        super.viewDidLoad()
        // 旧版本可能留下 Live Activity：启动时清掉，避免锁屏残留空卡片。
        LiveActivityManager.shared.end()
        title = "音乐雷达"
        view.backgroundColor = UIColor(red: 0.035, green: 0.043, blue: 0.07, alpha: 1)
        navigationItem.rightBarButtonItem = UIBarButtonItem(title: "刷新", style: .plain, target: self, action: #selector(reload))

        let cfg = WKWebViewConfiguration()
        cfg.allowsInlineMediaPlayback = true
        cfg.mediaTypesRequiringUserActionForPlayback = []
        cfg.preferences.javaScriptCanOpenWindowsAutomatically = false
        // 显式使用持久化数据仓库（这也是默认值），避免后续被误改成非持久化。
        cfg.websiteDataStore = WKWebsiteDataStore.default()
        // 注入原生桥：页面里的 window.MRHost 会推送到锁屏/控制中心
        cfg.userContentController.addUserScript(WKUserScript(
            source: ViewController.hostBridgeJS,
            injectionTime: .atDocumentStart,
            forMainFrameOnly: true
        ))
        // 启动时把原生存储回灌进 localStorage；并劫持三类歌单键的写入同步到原生文件。
        cfg.userContentController.addUserScript(WKUserScript(
            source: storeBridgeScript(),
            injectionTime: .atDocumentStart,
            forMainFrameOnly: true
        ))
        cfg.userContentController.add(WeakScriptHandler(self), name: "mrHost")
        cfg.userContentController.add(WeakScriptHandler(self), name: "mrDownload")
        cfg.userContentController.add(WeakScriptHandler(self), name: "mrStore")

        let wv = WKWebView(frame: .zero, configuration: cfg)
        wv.navigationDelegate = self
        wv.uiDelegate = self
        wv.scrollView.contentInsetAdjustmentBehavior = .never
        wv.isOpaque = false
        wv.backgroundColor = view.backgroundColor
        view.addSubview(wv)
        wv.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([
            wv.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            wv.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            wv.topAnchor.constraint(equalTo: view.topAnchor),
            wv.bottomAnchor.constraint(equalTo: view.bottomAnchor)
        ])
        webView = wv
        load()

        // Only configure the host category once. WebKit owns the active session
        // for HTML audio; activating the silent host at app transitions can interrupt it.
        configureAudioSession()
        setupRemoteCommands()
    }

    private func configureAudioSession() {
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback, mode: .default, options: [])
            // Do not call setActive here: the actual WebKit playback activates its session.
        } catch {
            NSLog("[AudioSession] Category configuration failed: %@", error.localizedDescription)
        }
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        UIApplication.shared.beginReceivingRemoteControlEvents()
        // 回到前台后把当前状态重新推给锁屏（例如从后台被系统短暂挂起）
        webView?.evaluateJavaScript("try{ if(window.__mrRestoreNative) window.__mrRestoreNative(); }catch(e){}", completionHandler: nil)
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        pushInsets()
    }

    private func load() {
        let url = URL(string: "http://127.0.0.1:\(port)/")!
        webView.load(URLRequest(url: url))
    }

    @objc private func reload() {
        resetDownloads()
        webView.reload()
    }

    private func resetDownloads() {
        downloadPage += 1
        songDownloads.cancelForPageReset()
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        resetDownloads()
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        resetDownloads()
    }

    private func pushInsets() {
        let insets = view.safeAreaInsets
        let js = "document.documentElement.style.setProperty('--sa-top','\(insets.top)px');" +
                 "document.documentElement.style.setProperty('--sa-bottom','\(insets.bottom)px');" +
                 "document.documentElement.style.setProperty('--sa-left','\(insets.left)px');" +
                 "document.documentElement.style.setProperty('--sa-right','\(insets.right)px');"
        webView.evaluateJavaScript(js, completionHandler: nil)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        pushInsets()
        migrateLocalStorageToStore()
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        showError(error)
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        showError(error)
    }

    private func showError(_ error: Error) {
        let alert = UIAlertController(title: "加载失败", message: error.localizedDescription + "\n请点右上角刷新重试", preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: "好", style: .default))
        present(alert, animated: true)
    }

    // MARK: - JS 对话框（window.confirm / alert / prompt）
    // WKWebView 默认不实现这些，window.confirm() 会直接返回 false，
    // 导致页面的「删除歌单 / 移除歌曲」等确认操作被静默取消。补上原生弹窗。

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void) {
        let alert = UIAlertController(title: nil, message: message, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: "取消", style: .cancel) { _ in completionHandler(false) })
        alert.addAction(UIAlertAction(title: "确定", style: .default) { _ in completionHandler(true) })
        present(alert, animated: true)
    }

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping () -> Void) {
        let alert = UIAlertController(title: "提示", message: message, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: "好", style: .default) { _ in completionHandler() })
        present(alert, animated: true)
    }

    func webView(_ webView: WKWebView, runJavaScriptPromptWithMessage message: String, defaultText: String?,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (String?) -> Void) {
        let alert = UIAlertController(title: nil, message: message, preferredStyle: .alert)
        alert.addTextField { $0.text = defaultText }
        alert.addAction(UIAlertAction(title: "取消", style: .cancel) { _ in completionHandler(nil) })
        alert.addAction(UIAlertAction(title: "确定", style: .default) { _ in completionHandler(alert.textFields?.first?.text) })
        present(alert, animated: true)
    }

    // MARK: - 原生桥：页面 → 锁屏/控制中心

    private static let hostBridgeJS = """
    (function(){
      if (window.MRHost) { return; }
      function send(o){ try { window.webkit.messageHandlers.mrHost.postMessage(o); } catch(e){} }
      window.MRHost = {
        updateFull: function(t,a,p,c,d,pos,l,qc,qi,m){ send({op:'updateFull',title:t||'',artist:a||'',playing:!!p,cover:c||'',dur:d||0,pos:pos||0,liked:l?1:0,qcount:qc||0,qindex:qi||0,media:m||''}); },
        update: function(t,a,p){ send({op:'update',title:t||'',artist:a||'',playing:!!p}); },
        idle: function(){ send({op:'idle'}); },
        arm: function(){ send({op:'arm'}); },
        disarm: function(){ send({op:'disarm'}); },
        prefetch: function(m){ send({op:'prefetch',media:m||''}); }
      };
    })();
    """

    // MARK: - 歌单原生持久化桥

    /// 生成 documentStart 注入脚本：先按原生快照回灌 localStorage，再劫持白名单键的写入。
    private func storeBridgeScript() -> String {
        let snapshot = store.snapshot()
        var seed: [String: String] = [:]
        for key in ViewController.syncKeys {
            if let value = snapshot[key] { seed[key] = value }
        }
        let seedJSON = (try? JSONSerialization.data(withJSONObject: seed, options: []))
            .flatMap { String(data: $0, encoding: .utf8) } ?? "{}"
        let keysJSON = (try? JSONSerialization.data(withJSONObject: ViewController.syncKeys, options: []))
            .flatMap { String(data: $0, encoding: .utf8) } ?? "[]"
        return """
        (function(){
          try{
            var seed = \(seedJSON);
            var keys = \(keysJSON);
            var allowed = {};
            for (var i=0;i<keys.length;i++){ allowed[keys[i]] = true; }
            // 1) 先把原生快照覆盖进本 origin 的 localStorage（以原生为权威）
            for (var s=0;s<keys.length;s++){
              var sk = keys[s];
              if (Object.prototype.hasOwnProperty.call(seed, sk)) {
                try { window.localStorage.setItem(sk, seed[sk]); } catch(e){}
              }
            }
            // 2) 再劫持写入，把歌单相关键的变化即时同步到原生存储
            var proto = window.Storage && window.Storage.prototype;
            if (proto && !proto.__mrStorePatched) {
              proto.__mrStorePatched = true;
              var post = function(op, key, value){
                try { window.webkit.messageHandlers.mrStore.postMessage({op:op, key:key, value:value}); } catch(e){}
              };
              var origSet = proto.setItem;
              var origRemove = proto.removeItem;
              var origClear = proto.clear;
              proto.setItem = function(key, value){
                var r = origSet.apply(this, arguments);
                try { if (allowed[key]) post('set', key, String(value)); } catch(e){}
                return r;
              };
              proto.removeItem = function(key){
                var r = origRemove.apply(this, arguments);
                try { if (allowed[key]) post('remove', key); } catch(e){}
                return r;
              };
              proto.clear = function(){
                var r = origClear.apply(this, arguments);
                try { post('clear'); } catch(e){}
                return r;
              };
            }
          }catch(e){}
        })();
        """
    }

    /// 处理页面推来的歌单存储变更。
    private func handleStoreMessage(_ body: Any) {
        guard let dict = body as? [String: Any] else { return }
        let op = dict["op"] as? String ?? ""
        let key = dict["key"] as? String ?? ""
        switch op {
        case "set":
            guard ViewController.syncKeys.contains(key),
                  let value = dict["value"] as? String,
                  value.utf8.count <= PersistentKeyValueStore.maxValueBytes else { return }
            store.set(value, for: key)
        case "remove":
            guard ViewController.syncKeys.contains(key) else { return }
            store.remove(key)
        case "clear":
            store.removeAll()
        default:
            break
        }
    }

    /// 首次升级后的兜底：把仍残留在 WebView localStorage 里的旧数据落进原生存储。
    private func migrateLocalStorageToStore() {
        let keysJSON = (try? JSONSerialization.data(withJSONObject: ViewController.syncKeys, options: []))
            .flatMap { String(data: $0, encoding: .utf8) } ?? "[]"
        let js = """
        (function(){ var out={}; var keys=\(keysJSON); for (var i=0;i<keys.length;i++){ try{ var v=window.localStorage.getItem(keys[i]); if(v!==null) out[keys[i]]=v; }catch(e){} } return JSON.stringify(out); })();
        """
        webView?.evaluateJavaScript(js) { [weak self] result, _ in
            guard let self = self,
                  let json = result as? String,
                  let data = json.data(using: .utf8),
                  let dict = (try? JSONSerialization.jsonObject(with: data)) as? [String: String] else { return }
            for (key, value) in dict where ViewController.syncKeys.contains(key) {
                self.store.set(value, for: key)
            }
        }
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        if message.name == "mrStore" {
            handleStoreMessage(message.body)
            return
        }
        if message.name == "mrDownload" {
            guard message.frameInfo.isMainFrame,
                  let origin = message.frameInfo.request.url,
                  origin.scheme == "http", origin.host == "127.0.0.1", origin.port == Int(port),
                  let body = message.body as? [String: Any] else { return }
            let generation = downloadPage
            songDownloads.handle(body) { [weak self] result in
                guard let self = self, self.downloadPage == generation,
                      let data = try? JSONSerialization.data(withJSONObject: result, options: [.fragmentsAllowed]),
                      let json = String(data: data, encoding: .utf8) else { return }
                self.webView?.evaluateJavaScript("window.__mrDownloadEvent && window.__mrDownloadEvent(\(json));", completionHandler: nil)
            }
            return
        }
        guard message.name == "mrHost", let body = message.body as? [String: Any] else { return }
        let op = body["op"] as? String ?? ""
        if op == "updateFull" {
            let mediaPath = body["media"] as? String ?? ""
            let token = mediaPath.range(of: "^/media/[a-f0-9]{36}$", options: .regularExpression) == nil ? nil : String(mediaPath.dropFirst(7))
            Playback.shared.pinMedia(token)
        }
        if op == "idle" {
            Playback.shared.pinMedia(nil)
            Playback.shared.pinNext(nil)
            updateNowPlaying(title: "", artist: "", playing: false, cover: "",
                             duration: 0, position: 0, clear: true)
            return
        }
        // 换曲窗口：曲末前后申请一段后台执行时间，避免进程被挂起导致本机服务不应答。
        if op == "arm" {
            armTransitionWindow()
            return
        }
        if op == "disarm" {
            endTransitionWindow()
            return
        }
        if op == "prefetch" {
            let path = body["media"] as? String ?? ""
            let token = path.range(of: "^/media/[a-f0-9]{36}$", options: .regularExpression) == nil
                ? nil : String(path.dropFirst(7))
            Playback.shared.pinNext(token)
            return
        }
        let title = body["title"] as? String ?? ""
        let artist = body["artist"] as? String ?? ""
        let playing = (body["playing"] as? NSNumber)?.boolValue ?? false
        let cover = body["cover"] as? String ?? ""
        let dur = (body["dur"] as? NSNumber)?.doubleValue ?? 0   // 毫秒
        let pos = (body["pos"] as? NSNumber)?.doubleValue ?? 0   // 毫秒
        let qcount = (body["qcount"] as? NSNumber)?.intValue ?? 0
        let qindex = (body["qindex"] as? NSNumber)?.intValue ?? 0

        // 换曲看门狗：只有「真的开始播新歌」才释放后台窗口，取曲途中不能放。
        if title != lastTitle { lastTitle = title }
        if playing && title != lastPlayingTitle { lastPlayingTitle = title; endTransitionWindow() }
        lastRemaining = dur > 0 ? max(0, (dur - pos) / 1000.0) : 0
        lastPlaying = playing

        if title.isEmpty && artist.isEmpty && !playing {
            updateNowPlaying(title: "", artist: "", playing: false, cover: "",
                             duration: 0, position: 0, clear: true)
            return
        }
        updateNowPlaying(title: title, artist: artist, playing: playing, cover: cover,
                         duration: dur / 1000.0, position: pos / 1000.0, clear: false,
                         queueCount: qcount, queueIndex: qindex)
    }

    private func updateNowPlaying(title: String, artist: String, playing: Bool,
                                  cover: String, duration: Double, position: Double, clear: Bool,
                                  queueCount: Int = 0, queueIndex: Int = 0) {
        let center = MPNowPlayingInfoCenter.default()
        if clear {
            center.nowPlayingInfo = nil
            center.playbackState = .stopped
            LiveActivityManager.shared.end()
            return
        }
        var info: [String: Any] = [:]
        info[MPMediaItemPropertyTitle] = title.isEmpty ? "音乐雷达" : title
        if !artist.isEmpty { info[MPMediaItemPropertyArtist] = artist }
        if duration > 0 { info[MPMediaItemPropertyPlaybackDuration] = duration }
        info[MPNowPlayingInfoPropertyElapsedPlaybackTime] = max(0, position)
        info[MPNowPlayingInfoPropertyPlaybackRate] = playing ? 1.0 : 0.0
        info[MPNowPlayingInfoPropertyIsLiveStream] = false
        if queueCount > 0 {
            info[MPNowPlayingInfoPropertyPlaybackQueueCount] = queueCount
            info[MPNowPlayingInfoPropertyPlaybackQueueIndex] = max(0, queueIndex)
        }
        if let art = artworkCache[cover] {
            info[MPMediaItemPropertyArtwork] = art
        } else if !cover.isEmpty {
            loadArtwork(cover)
        }
        center.nowPlayingInfo = info
        center.playbackState = playing ? .playing : .paused

        // 灵动岛交给系统 Now Playing（MediaSession/MPNowPlayingInfoCenter）展示，避免自建 Live Activity 与系统卡片重复。
    }

    private func resolveCoverURL(_ raw: String) -> URL? {
        if raw.isEmpty { return nil }
        if raw.hasPrefix("data:") { return nil }
        if raw.hasPrefix("http://") || raw.hasPrefix("https://") { return URL(string: raw) }
        if raw.hasPrefix("/") { return URL(string: "http://127.0.0.1:\(port)\(raw)") }
        // 相对 CDN 路径（如 //y.gtimg.cn/...）
        if raw.hasPrefix("//") { return URL(string: "https:" + raw) }
        return URL(string: raw)
    }

    private func loadArtwork(_ cover: String) {
        guard !artworkLoading.contains(cover), artworkCache[cover] == nil else { return }
        guard let url = resolveCoverURL(cover) else { return }
        artworkLoading.insert(cover)
        var req = URLRequest(url: url)
        req.timeoutInterval = 12
        req.setValue("https://y.qq.com/", forHTTPHeaderField: "Referer")
        URLSession.shared.dataTask(with: req) { [weak self] data, _, _ in
            guard let self = self else { return }
            self.artworkLoading.remove(cover)
            guard let data = data, let image = UIImage(data: data), image.size.width > 1 else { return }
            let artwork = MPMediaItemArtwork(boundsSize: image.size) { _ in image }
            self.artworkCache[cover] = artwork
            // 若当前仍是同一封面，补进 nowPlayingInfo
            if var info = MPNowPlayingInfoCenter.default().nowPlayingInfo {
                info[MPMediaItemPropertyArtwork] = artwork
                MPNowPlayingInfoCenter.default().nowPlayingInfo = info
            }
        }.resume()
    }

    // MARK: - 后台换曲窗口

    /// 曲末换曲时 App 若被挂起，本机 HTTP 服务就没人应答，页面里的 fetch 会永远挂着。
    /// 这里在换曲前后申请一段后台执行时间（最长 60 秒），并用看门狗兜底催一次换曲。
    private var bgTask: UIBackgroundTaskIdentifier = .invalid
    private var bgTimer: Timer?
    private var advanceWatchdog: DispatchWorkItem?
    private var watchdogRetries = 0
    private var lastTitle = ""
    private var lastPlayingTitle = ""
    private var lastRemaining: Double = 0
    private var lastPlaying = false

    private func armTransitionWindow() {
        DispatchQueue.main.async { [weak self] in
            guard let self = self else { return }
            self.advanceWatchdog?.cancel()
            self.advanceWatchdog = nil
            self.releaseBackgroundWindow()
            self.bgTask = UIApplication.shared.beginBackgroundTask(withName: "mr-track-advance") { [weak self] in
                self?.endTransitionWindow()
            }
            self.bgTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: false) { [weak self] _ in
                self?.endTransitionWindow()
            }
            self.scheduleAdvanceWatchdog()
        }
    }

    private func releaseBackgroundWindow() {
        bgTimer?.invalidate()
        bgTimer = nil
        if bgTask != .invalid {
            UIApplication.shared.endBackgroundTask(bgTask)
            bgTask = .invalid
        }
    }

    private func endTransitionWindow() {
        advanceWatchdog?.cancel()
        advanceWatchdog = nil
        watchdogRetries = 0
        releaseBackgroundWindow()
    }

    private func scheduleAdvanceWatchdog() {
        let remaining = max(0, lastRemaining)
        let target = lastPlayingTitle
        let item = DispatchWorkItem { [weak self] in
            guard let self = self else { return }
            guard self.lastPlayingTitle == target else {
                self.endTransitionWindow()
                return
            }
            // 还停在原来那首：用户是主动暂停的话就别硬切。
            if !self.lastPlaying && self.lastRemaining > 2 {
                self.endTransitionWindow()
                return
            }
            self.watchdogRetries += 1
            self.eval("window.__mrNativeNext && window.__mrNativeNext()")
            if self.watchdogRetries < 2 {
                self.armTransitionWindow()   // 重新申请窗口并再排一次
            } else {
                self.endTransitionWindow()
            }
        }
        advanceWatchdog = item
        // 留 12 秒余量：取曲本身可能要 6~10 秒，太早催会打断正常换曲。
        DispatchQueue.main.asyncAfter(deadline: .now() + remaining + 12, execute: item)
    }

    // MARK: - 锁屏/耳机键 → 页面

    private func setupRemoteCommands() {
        guard !remoteConfigured else { return }
        remoteConfigured = true
        let c = MPRemoteCommandCenter.shared()

        c.playCommand.isEnabled = true
        c.playCommand.addTarget { [weak self] _ in
            self?.eval("window.__mrNativeToggle && window.__mrNativeToggle('play')")
            return .success
        }
        c.pauseCommand.isEnabled = true
        c.pauseCommand.addTarget { [weak self] _ in
            self?.eval("window.__mrNativeToggle && window.__mrNativeToggle('pause')")
            return .success
        }
        c.togglePlayPauseCommand.isEnabled = true
        c.togglePlayPauseCommand.addTarget { [weak self] _ in
            self?.eval("window.__mrNativeToggle && window.__mrNativeToggle()")
            return .success
        }
        c.nextTrackCommand.isEnabled = true
        c.nextTrackCommand.addTarget { [weak self] _ in
            self?.eval("window.__mrNativeNext && window.__mrNativeNext()")
            return .success
        }
        c.previousTrackCommand.isEnabled = true
        c.previousTrackCommand.addTarget { [weak self] _ in
            self?.eval("window.__mrNativePrev && window.__mrNativePrev()")
            return .success
        }
        c.changePlaybackPositionCommand.isEnabled = true
        c.changePlaybackPositionCommand.addTarget { [weak self] event in
            guard let e = event as? MPChangePlaybackPositionCommandEvent else { return .commandFailed }
            let ms = Int(e.positionTime * 1000.0)
            self?.eval("window.__mrNativeSeek && window.__mrNativeSeek(\(ms))")
            return .success
        }
        // 未使用的命令关掉，避免控制中心出现无效按钮
        c.skipBackwardCommand.isEnabled = false
        c.skipForwardCommand.isEnabled = false
        c.seekBackwardCommand.isEnabled = false
        c.seekForwardCommand.isEnabled = false
        c.ratingCommand.isEnabled = false
    }

    private func eval(_ js: String) {
        DispatchQueue.main.async { [weak self] in
            self?.webView?.evaluateJavaScript("try{ \(js); }catch(e){}", completionHandler: nil)
        }
    }
}
