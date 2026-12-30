//! 发现页横幅的浏览状态，显式点播之前不改变引擎和播放队列。
use super::{
    first_of, LoadTicket, Nav, Queue, QueueOrigin, Root, ViewTakeover, RECOMMENDATION_DEADLINE,
};
use gpui::prelude::*;
use gpui::Context;
use sodam_core::library::{self, RecommendedStart, SceneCard, SceneCardKind};
use sodam_core::models::SceneItem;
use sodam_core::session::Session;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Feature {
    #[default]
    Feed,
    Fresh,
    Playlist,
}

#[derive(Default)]
pub(crate) struct Carousel {
    pub active: Feature,
    pub fresh: Option<RecommendedStart>,
    pub playlist: Option<SceneCard>,
    loading_fresh: bool,
    generation: u64,
    // 悬停标志只在横幅元素挂载期间有效，虚拟列表卸载时自动解除暂停。
    hovering: std::rc::Weak<()>,
    pub(super) detached_feed: bool,
    pub(super) fresh_is_queue: bool,
    timer: Option<gpui::Task<()>>,
}

impl Carousel {
    pub fn available(&self) -> impl Iterator<Item = Feature> {
        [
            Some(Feature::Feed),
            self.fresh.as_ref().map(|_| Feature::Fresh),
            self.playlist.as_ref().map(|_| Feature::Playlist),
        ]
        .into_iter()
        .flatten()
    }

    fn next(&self) -> Feature {
        self.available()
            .skip_while(|slot| *slot != self.active)
            .nth(1)
            .unwrap_or_default()
    }

    pub(super) fn leave(&mut self) {
        self.timer = None;
        self.hovering = Default::default();
        self.active = Feature::Feed;
    }

    fn choose_playlist(&mut self, cards: &[SceneCard]) {
        if self.playlist.is_some() {
            return;
        }
        let playlists: Vec<_> = cards
            .iter()
            .filter(|card| {
                card.kind == SceneCardKind::Playlist
                    && !card.playlist.cover.is_empty()
                    && !card.playlist.id.is_empty()
            })
            .collect();
        self.playlist = playlists
            .get(Queue::random_start(playlists.len()))
            .copied()
            .cloned();
    }
}

impl Root {
    pub(super) fn reset_discovery(&mut self) {
        // 独立请求按自己的代数作废，不与同一账号的会员状态刷新共用生命周期。
        self.discover_request_seq = self.discover_request_seq.wrapping_add(1);
        self.discover_tracks = Default::default();
        self.discover_source = None;
        self.recommendation = None;
        self.loading_discover = false;
        self.loading_more_discover = false;
        self.discover_page_feed_seq = None;
        self.discover_error = None;
        self.recommendation_error = None;
        self.carousel = Carousel {
            generation: self.carousel.generation.wrapping_add(1),
            detached_feed: self.queue_origin == QueueOrigin::Feed,
            ..Default::default()
        };
        self.discover_list.reset(0);
    }

    pub(crate) fn initial_feed_failed(&self) -> bool {
        self.queue_origin == QueueOrigin::None
            && self.queue.is_empty()
            && self.recommendation_error.is_some()
    }

    pub(crate) fn live_discover_feed(&self) -> bool {
        self.queue_origin == QueueOrigin::Feed && !self.carousel.detached_feed
    }

    pub(crate) fn fresh_banner_matches_queue(&self) -> bool {
        self.carousel.fresh_is_queue
            && matches!(&self.queue_origin,QueueOrigin::FeedMode(mode) if mode == "fresh")
    }

    pub(super) fn record_mode_click(&mut self, key: &str) {
        if key.is_empty() {
            return;
        }
        let count = self.settings.mode_clicks.entry(key.to_owned()).or_default();
        *count = count.saturating_add(1);
        self.save_settings();
    }

    /// 首屏默认推荐就绪后再预载另外两张，探索卡沿用听歌模式页的请求和缓存。
    pub(super) fn prepare_carousel(&mut self, cx: &mut Context<Self>) {
        if self.nav != Nav::Home
            || self.settings.cookie.trim().is_empty()
            || self.switching_queue.is_some()
        {
            return;
        }
        let tracks = if self.live_discover_feed() {
            &self.queue_cache.1
        } else {
            &self.discover_tracks
        };
        let Some(first) = tracks.first() else {
            return;
        };
        let cover = first.cover.clone();
        self.ensure_original_cover(&cover, cx);
        if !self.carousel.loading_fresh && self.carousel.fresh.is_none() {
            self.load_fresh_preview(cx);
        }
        if self.scene_cards.is_empty() && !self.loading_scene_cards && !self.scene_cards_failed {
            self.loading_scene_cards = true;
            self.start_scene_cards_request(Vec::new(), cx);
        }
        self.prepare_extra_slides(cx);
    }

    pub(super) fn prepare_extra_slides(&mut self, cx: &mut Context<Self>) {
        if self.nav != Nav::Home {
            return;
        }
        self.carousel.choose_playlist(&self.scene_cards);
        if let Some(card) = &self.carousel.playlist {
            let cover = card.playlist.cover.clone();
            self.ensure_original_cover(&cover, cx);
        }
        if let Some(track) = self
            .carousel
            .fresh
            .as_ref()
            .and_then(|page| page.tracks.first())
        {
            let cover = track.cover.clone();
            self.ensure_original_cover(&cover, cx);
        }
        if self.carousel.timer.is_none() {
            self.arm_carousel(cx);
        }
    }

    fn load_fresh_preview(&mut self, cx: &mut Context<Self>) {
        self.carousel.loading_fresh = true;
        let generation = self.carousel.generation;
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            // 预览不重复上报播放记录。保留首批和分页游标，点击时不再请求另一批歌。
            library::recommended_scene_start(
                &Session::new(settings),
                SceneItem::local_seed("新鲜模式", "fresh"),
                &[],
            )
        });
        cx.spawn(async move |this, cx| {
            let mut work = work;
            let result = first_of(
                &mut work,
                cx.background_executor().timer(RECOMMENDATION_DEADLINE),
            )
            .await;
            if result.is_none() {
                work.detach();
            }
            let _ = this.update(cx, |root, cx| {
                if root.carousel.generation != generation {
                    return;
                }
                root.carousel.loading_fresh = false;
                if let Some(Ok(page)) = result {
                    root.carousel.fresh = Some(page);
                    root.prepare_extra_slides(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn arm_carousel(&mut self, cx: &mut Context<Self>) {
        self.carousel.timer = None;
        if self.nav != Nav::Home || self.carousel.available().count() < 2 || cx.reduce_motion() {
            return;
        }
        self.carousel.timer = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            if this
                .update(cx, |root, cx| {
                    let top = root.discover_list.logical_scroll_top();
                    if root.nav == Nav::Home
                        && !cx.reduce_motion()
                        && root.carousel.hovering.upgrade().is_none()
                        && top.item_ix == 0
                        && f32::from(top.offset_in_item) < crate::ui::theme::size::BANNER_HEIGHT
                    {
                        root.carousel.active = root.carousel.next();
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        }));
    }

    pub(crate) fn hover_carousel(&mut self, hovering: std::rc::Weak<()>, cx: &mut Context<Self>) {
        self.carousel.hovering = hovering;
        self.arm_carousel(cx);
    }

    fn resume_feature(&mut self, cx: &mut Context<Self>) {
        if self.pending_track.is_some() {
            if let Some((seq, play)) = &mut self.pending_preload {
                if *seq == self.play_seq {
                    *play = true;
                }
            }
        } else if !self.playing {
            self.toggle_play(cx);
        }
        self.open_playback(cx);
    }

    pub(crate) fn select_feature(&mut self, slot: Feature, cx: &mut Context<Self>) {
        if self.carousel.available().any(|candidate| candidate == slot) {
            self.carousel.active = slot;
            self.arm_carousel(cx);
            cx.notify();
        }
    }

    pub(crate) fn play_feature(&mut self, slot: Feature, cx: &mut Context<Self>) {
        if self.nav != Nav::Home || self.switching_queue.is_some() {
            return;
        }
        match slot {
            Feature::Feed => {
                if self.live_discover_feed() {
                    if self.queue.index() == 0 {
                        self.resume_feature(cx);
                        return;
                    }
                    self.jump_in_queue(0, cx);
                } else {
                    self.play_selected_arc(self.discover_tracks.clone(), 0, cx);
                }
                if self.live_discover_feed() && self.queue.index() == 0 {
                    self.open_playback(cx);
                }
            }
            Feature::Fresh => {
                let Some(page) = self.carousel.fresh.clone() else {
                    return;
                };
                let Some(track) = page.tracks.first() else {
                    return;
                };
                self.record_mode_click("fresh");
                if self.fresh_banner_matches_queue()
                    && self
                        .queue
                        .current()
                        .is_some_and(|playing| playing.id == track.id)
                {
                    self.resume_feature(cx);
                    return;
                }
                if self.block_explicit_play(track, cx) {
                    return;
                }
                self.abandon_queue_switch();
                self.pending_track = None;
                self.activate_recommended_queue(
                    page.source,
                    page.tracks,
                    self.tr("听歌模式"),
                    true,
                    LoadTicket {
                        take_over: ViewTakeover::Take,
                        switch_seq: self.queue_switch_seq,
                    },
                    cx,
                );
                self.carousel.fresh_is_queue = true;
            }
            Feature::Playlist => {
                if let Some(card) = self.carousel.playlist.clone() {
                    if matches!(&self.queue_origin, QueueOrigin::Playlist(id) if id == &card.playlist.id)
                        && !self.queue.is_empty()
                    {
                        self.resume_feature(cx);
                    } else {
                        self.start_scene_card(card, cx);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sodam_core::models::{PlaylistItem, TrackItem};

    #[test]
    fn hover_ends_when_virtual_header_is_unmounted() {
        let mounted = std::rc::Rc::new(());
        let carousel = Carousel {
            hovering: std::rc::Rc::downgrade(&mounted),
            ..Default::default()
        };
        assert!(carousel.hovering.upgrade().is_some());
        drop(mounted);
        assert!(carousel.hovering.upgrade().is_none());
    }

    #[test]
    fn slides_follow_source_order_even_when_playlist_arrives_first() {
        let mut carousel = Carousel::default();
        assert_eq!(carousel.next(), Feature::Feed);
        let mut card = SceneCard {
            kind: SceneCardKind::Radio,
            inner_block_id: "a".into(),
            playlist: PlaylistItem {
                id: "a".into(),
                cover: "cover".into(),
                ..Default::default()
            },
            radio: None,
        };
        carousel.choose_playlist(&[card.clone()]);
        assert!(carousel.playlist.is_none());
        card.kind = SceneCardKind::Playlist;
        carousel.choose_playlist(&[card]);
        assert_eq!(carousel.next(), Feature::Playlist);
        carousel.fresh = Some(RecommendedStart {
            source: Default::default(),
            tracks: vec![TrackItem::default()],
        });
        assert_eq!(carousel.next(), Feature::Fresh);
        carousel.active = Feature::Fresh;
        assert_eq!(carousel.next(), Feature::Playlist);
        carousel.active = Feature::Playlist;
        assert_eq!(carousel.next(), Feature::Feed);
        carousel.leave();
        assert_eq!(carousel.active, Feature::Feed);
    }
}
