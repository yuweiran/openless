struct ReservationObservedEngine {
    bound: Arc<Mutex<Option<SessionId>>>,
    starts: Arc<std::sync::atomic::AtomicUsize>,
}
impl DictationEngine for ReservationObservedEngine {
    fn start(
        &self,
        id: SessionId,
        context: Arc<DictationContext>,
        progress: Arc<dyn EngineProgressSink>,
    ) -> BoxFuture<'static, Result<(), BackendError>> {
        assert_eq!(
            *self.bound.lock().unwrap(),
            Some(id),
            "host must bind before even synchronous engine.start"
        );
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        FakeEngine.start(id, context, progress)
    }
    fn finish(
        &self,
        id: SessionId,
        progress: Arc<dyn EngineProgressSink>,
    ) -> BoxFuture<'static, Result<EngineResult, EngineFailure>> {
        FakeEngine.finish(id, progress)
    }
    fn cancel(&self, id: SessionId) -> BoxFuture<'static, Result<(), BackendError>> {
        FakeEngine.cancel(id)
    }
}
fn reservation_observer_backend() -> (
    TestBackend,
    Arc<Mutex<Option<SessionId>>>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let dir = TestDataDir::new("reservation-observer");
    let bound = Arc::new(Mutex::new(None));
    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = OpenLessBackend::new(
        BackendConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        },
        BackendDependencies {
            host_actions: Arc::new(FakeHost::default()),
            text_inserter: Arc::new(FakeInserter),
            credential_store: Arc::new(crate::credentials::InMemoryCredentialStore::default()),
            task_spawner: Arc::new(TokioTaskSpawner),
            dictation_engine: Arc::new(ReservationObservedEngine {
                bound: bound.clone(),
                starts: starts.clone(),
            }),
            ..BackendDependencies::unsupported()
        },
    )
    .unwrap();
    (
        TestBackend {
            backend,
            _data_dir: dir,
        },
        bound,
        starts,
    )
}
#[tokio::test]
async fn reservation_observer_precedes_immediately_ready_engine_start() {
    let (b, bound, starts) = reservation_observer_backend();
    b.start().await.unwrap();
    let id = b
        .start_dictation_with_reservation_observer(
            DictationStartOptions {
                insert_text: false,
                ..Default::default()
            },
            |id| {
                assert_eq!(b.snapshot().dictation.session_id, Some(id));
                assert_eq!(b.snapshot().dictation.phase, DictationPhase::Starting);
                assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
                *bound.lock().unwrap() = Some(id);
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(b.snapshot().dictation.session_id, Some(id));
    b.cancel_dictation(Some(id)).await.unwrap();
}
#[tokio::test]
async fn reservation_observer_rejection_never_starts_engine_and_releases_busy() {
    let (b, bound, starts) = reservation_observer_backend();
    b.start().await.unwrap();
    let error = b
        .start_dictation_with_reservation_observer(DictationStartOptions::default(), |_| {
            Err(BackendError::new(
                BackendErrorCode::PermissionDenied,
                "fixture admission revoked",
            ))
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, BackendErrorCode::PermissionDenied);
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(b.snapshot().dictation.session_id, None);
    assert!(b.list_history().unwrap().is_empty());
    let id = b
        .start_dictation_with_reservation_observer(DictationStartOptions::default(), |id| {
            *bound.lock().unwrap() = Some(id);
            Ok(())
        })
        .await
        .unwrap();
    b.cancel_dictation(Some(id)).await.unwrap();
}
#[tokio::test]
async fn reservation_observer_busy_does_not_bind_or_cancel_another_session() {
    let (b, bound, _) = reservation_observer_backend();
    b.start().await.unwrap();
    let id = b
        .start_dictation_with_reservation_observer(DictationStartOptions::default(), |id| {
            *bound.lock().unwrap() = Some(id);
            Ok(())
        })
        .await
        .unwrap();
    let error = b
        .start_dictation_with_reservation_observer(DictationStartOptions::default(), |_| {
            panic!("busy start must not invoke observer")
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, BackendErrorCode::Busy);
    assert_eq!(b.snapshot().dictation.session_id, Some(id));
    b.cancel_dictation(Some(id)).await.unwrap();
}
#[tokio::test]
async fn reservation_observer_panic_is_contained_and_reservation_is_retired() {
    let (b, _, starts) = reservation_observer_backend();
    b.start().await.unwrap();
    let error = b
        .start_dictation_with_reservation_observer(DictationStartOptions::default(), |_| {
            panic!("fixture observer panic")
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, BackendErrorCode::Platform);
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(b.snapshot().dictation.session_id, None);
    assert!(b.list_history().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotkey_target_capture_allows_release_and_cancel_before_feedback() {
    use crate::shared_types::{HotkeyMode, ShortcutBinding};
    use std::time::{Duration, Instant};

    struct SlowTarget {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<SessionId>>>,
        resume: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl TextInserter for SlowTarget {
        fn capture_target_for_session(&self, id: SessionId) -> Option<crate::CapturedTextTarget> {
            let entered = self.entered.lock().unwrap().take().unwrap();
            entered.send(id).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            None
        }

        fn begin(
            &self,
            id: SessionId,
            context: Arc<DictationContext>,
        ) -> BoxFuture<'static, Result<Arc<dyn TextInsertionSession>, BackendError>> {
            FakeInserter.begin(id, context)
        }
    }

    // Exercise both immediate admission and the modifier-grace branch.
    for modifier_chord in [false, true] {
        let (mut backend, host) = backend();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        backend.backend.deps.text_inserter = Arc::new(SlowTarget {
            entered: Mutex::new(Some(entered_tx)),
            resume: Mutex::new(resume_rx),
        });
        let backend = Arc::new(backend);
        backend.start().await.unwrap();
        let mut prefs = backend.get_preferences();
        prefs.hotkey.mode = HotkeyMode::Hold;
        prefs.dictation_hotkey = if modifier_chord {
            ShortcutBinding {
                primary: "ModifierChord".into(),
                modifiers: vec!["ctrl-left".into(), "cmd-left".into()],
            }
        } else {
            ShortcutBinding {
                primary: "F9".into(),
                modifiers: vec!["ctrl".into()],
            }
        };
        backend.set_preferences(prefs).unwrap();
        let at = Instant::now();
        let press = tokio::spawn({
            let backend = backend.clone();
            async move {
                backend
                    .dispatch_dictation_hotkey_edge(DictationHotkeyEdge::Pressed { press_id: 1, at })
                    .await
            }
        });
        let id = tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        assert!(backend.hotkey.try_lock().is_ok());
        assert!(backend.hotkey_dispatch_gate.try_lock().is_ok());
        let snapshot = backend.snapshot().dictation;
        assert_eq!(snapshot.phase, DictationPhase::Starting);
        assert_eq!(snapshot.session_id, Some(id));
        assert_eq!(
            backend.start_dictation().await.unwrap_err().code,
            BackendErrorCode::Busy
        );
        let feedback_shown = || {
            host.0.lock().unwrap().iter().any(|action| {
                matches!(action, HostAction::ShowDictationFeedback)
            }) || backend.events.replay_after(0).events.iter().any(|event| {
                matches!(&event.kind, BackendEventKind::DictationStateChanged(state)
                    if state.session_id == Some(id) && state.phase == DictationPhase::Starting)
            })
        };
        assert!(!feedback_shown());
        if modifier_chord {
            let cancelled = backend
                .dispatch_dictation_hotkey_edge(DictationHotkeyEdge::Combined {
                    press_id: 1,
                    at: Instant::now(),
                })
                .await
                .unwrap();
            assert_eq!(cancelled, CliDispatchOutcome::DictationCancelled);
            resume.send(()).unwrap();
            assert_eq!(
                press.await.unwrap().unwrap_err().code,
                BackendErrorCode::Cancelled
            );
            assert!(!feedback_shown());
        } else {
            let mut release = std::pin::pin!(backend.dispatch_dictation_hotkey_edge(
                DictationHotkeyEdge::Released {
                    press_id: 1,
                    at: Instant::now(),
                }
            ));
            assert!(futures_util::poll!(release.as_mut()).is_pending());
            resume.send(()).unwrap();
            assert_eq!(
                press.await.unwrap().unwrap(),
                CliDispatchOutcome::DictationStarted(id)
            );
            assert!(feedback_shown());
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(2), release).await.unwrap().unwrap(),
                CliDispatchOutcome::DictationCompleted(result) if result.session_id == id
            ));
        }
        assert_eq!(backend.snapshot().dictation.phase, DictationPhase::Idle);
    }
}
