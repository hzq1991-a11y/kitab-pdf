//! Scene-only single-flight preparation. Area retains its existing lock discipline.
use super::scene_flight::{FlightError, Joined, Outcome};
use super::*;

fn adequate(cached: &CachedScene, detail: f32) -> bool {
    cached.info.scaled_images == 0 || cached.info.detail >= detail
}

impl PdfSceneEngine {
    pub(super) fn shared_scene(
        &self,
        doc: &Arc<Doc>,
        page: u32,
        detail: f32,
        settings: u64,
        wanted: Wanted,
    ) -> Result<Option<Arc<kitab_pdf_scene::PageScene>>, String> {
        let revision = Arc::clone(&self.image_settings);
        let document = Arc::clone(doc);
        let check: Wanted = Arc::new(move || {
            !document.closed.load(Ordering::Acquire)
                && revision.load(Ordering::Acquire) == settings
                && wanted()
        });
        if std::env::var_os("KITAB_PDF_SCENE_SERIAL").is_some() {
            return compiled_scene_with_settings_when(doc, page, detail, settings, check.as_ref());
        }
        self.shared_scene_inner(doc, page, detail, settings, check)
    }

    fn shared_scene_inner(
        &self,
        doc: &Arc<Doc>,
        page: u32,
        requested: f32,
        settings: u64,
        check: Wanted,
    ) -> Result<Option<Arc<kitab_pdf_scene::PageScene>>, String> {
        let detail = image_detail(requested, settings);
        let mut timing =
            pipeline_trace::Trace::new("scene", doc, page, settings, f64::from(detail));
        loop {
            if !check() {
                return Ok(None);
            }
            {
                let mut cache = timing
                    .measure("scene_lock_wait", || doc.scenes.lock())
                    .map_err(|_| "scene cache lock is poisoned")?;
                if !check() {
                    return Ok(None);
                }
                if cache.image_settings != settings {
                    // Revisions are monotonic; an old request cannot reset a newer cache.
                    if cache.image_settings >> 4 > settings >> 4 {
                        return Ok(None);
                    }
                    *cache = SceneCache {
                        image_settings: settings,
                        ..SceneCache::default()
                    };
                    doc.tile_bounds
                        .lock()
                        .map_err(|_| "tile bounds lock is poisoned")?
                        .clear();
                    doc.unsupported_pages
                        .lock()
                        .map_err(|_| "page diagnostics lock is poisoned")?
                        .clear();
                }
                if let Some(reason) = doc
                    .unsupported_pages
                    .lock()
                    .map_err(|_| "page diagnostics lock is poisoned")?
                    .get(&page)
                {
                    return Err(format!("native PDF page requires fallback: {reason}"));
                }
                if let Some(cached) = cache.pages.get(&page).filter(|c| adequate(c, detail)) {
                    let scene = Arc::clone(&cached.scene);
                    cache.touch(page);
                    return Ok(check().then_some(scene));
                }
            }
            let result = match doc.scene_flights.join((page, settings), Arc::clone(&check)) {
                Joined::Waiter(waiter) => timing.measure("scene_flight_wait", || waiter.wait()),
                Joined::Leader(leader) => {
                    let result: Outcome<CachedScene> = (|| {
                        let _permit = timing
                            .measure("scene_admission_wait", || {
                                self.scene_admission.acquire(|| leader.wanted())
                            })
                            .ok_or(FlightError::Cancelled)?;
                        {
                            let cache = doc.scenes.lock().map_err(|_| {
                                FlightError::Failed("scene cache lock is poisoned".into())
                            })?;
                            if cache.image_settings != settings || !leader.wanted() {
                                return Err(FlightError::Cancelled);
                            }
                            if let Some(reason) = doc
                                .unsupported_pages
                                .lock()
                                .map_err(|_| {
                                    FlightError::Failed("page diagnostics lock is poisoned".into())
                                })?
                                .get(&page)
                            {
                                return Err(FlightError::Failed(format!(
                                    "native PDF page requires fallback: {reason}"
                                )));
                            }
                            if let Some(cached) =
                                cache.pages.get(&page).filter(|c| adequate(c, detail))
                            {
                                return Ok(Arc::new(CachedScene {
                                    scene: Arc::clone(&cached.scene),
                                    info: cached.info,
                                }));
                            }
                        }
                        #[cfg(test)]
                        if let Some(hook) = &doc.compile_hook {
                            hook(page, detail);
                        }
                        let mut memory = self.scene_memory.start(timing.enabled(), 0);
                        let compiled = timing
                            .measure("compile", || {
                                compile_page_at_when(&doc.pdf, page as usize, detail, &|| {
                                    leader.wanted()
                                })
                            })
                            .map_err(|e| FlightError::Failed(e.to_string()))?;
                        // A cancelled recording is not a scene: nothing may be
                        // published, and other subscribers keep their own flights.
                        let Some((scene, skipped, info)) = compiled else {
                            crate::trace_gpu(&format!(
                                "scene: page {page} compile cancelled while recording"
                            ));
                            return Err(FlightError::Cancelled);
                        };
                        memory.output(info.image_bytes);
                        if !leader.wanted() {
                            return Err(FlightError::Cancelled);
                        }
                        let mut cache = timing
                            .measure("scene_publish_lock_wait", || doc.scenes.lock())
                            .map_err(|_| {
                                FlightError::Failed("scene cache lock is poisoned".into())
                            })?;
                        if cache.image_settings != settings
                            || self.image_settings.load(Ordering::Acquire) != settings
                            || doc.closed.load(Ordering::Acquire)
                            || !leader.wanted()
                        {
                            return Err(FlightError::Cancelled);
                        }
                        if let Some(reason) = info
                            .diagnostics
                            .fallback_reason()
                            .or_else(|| (skipped != 0).then_some("unsupported drawing operation"))
                        {
                            doc.unsupported_pages
                                .lock()
                                .map_err(|_| {
                                    FlightError::Failed("page diagnostics lock is poisoned".into())
                                })?
                                .insert(page, reason);
                            return Err(FlightError::Failed(format!(
                                "native PDF page requires fallback: {reason}"
                            )));
                        }
                        if let Some(cached) = cache.pages.get(&page).filter(|c| adequate(c, detail))
                        {
                            return Ok(Arc::new(CachedScene {
                                scene: Arc::clone(&cached.scene),
                                info: cached.info,
                            }));
                        }
                        let result = Arc::new(CachedScene {
                            scene: Arc::new(scene),
                            info,
                        });
                        cache.insert(page, Arc::clone(&result.scene), info);
                        Ok(result)
                    })();
                    if timing.enabled() {
                        let bytes = result.as_ref().map_or(0, |cached| cached.info.image_bytes);
                        timing.memory(0, bytes, 0, self.scene_memory.snapshot());
                    }
                    let returned = Arc::new(result.clone());
                    leader.complete(result);
                    returned
                }
            };
            if !check() {
                return Ok(None);
            }
            match result.as_ref() {
                Ok(cached) if adequate(cached, detail) => {
                    return Ok(Some(Arc::clone(&cached.scene)));
                }
                Ok(_) | Err(FlightError::Cancelled) => continue,
                Err(FlightError::Failed(error)) => return Err(error.clone()),
            }
        }
    }
}

#[cfg(test)]
mod tests;
