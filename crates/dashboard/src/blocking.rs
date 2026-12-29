use std::net::IpAddr;

use api::{BlockingPause, BlockingScope, ObservedClient, PauseBlockingRequest, StatsWindow};
use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;

use crate::{
    api_client::{self, FetchError},
    components::{
        button::{Button, ButtonVariant},
        card::{Card, CardContent, CardDescription, CardHeader, CardTitle},
        input::Input,
    },
    format::client_name,
};

#[derive(Clone)]
struct ObservedPause {
    status: BlockingPause,
    received_at_ms: f64,
}

impl ObservedPause {
    fn remaining_seconds(&self, now_ms: f64) -> u64 {
        let elapsed_ms = (now_ms - self.received_at_ms).max(0.0);
        ((self.status.remaining_ms as f64 - elapsed_ms).max(0.0) / 1000.0).ceil() as u64
    }
}

fn monotonic_ms() -> f64 {
    web_sys::window()
        .expect("dashboard requires a browser window")
        .performance()
        .expect("dashboard requires a performance clock")
        .now()
}

#[component]
pub fn BlockingPanel(page_visible: ReadSignal<bool>, on_logged_out: EventHandler<()>) -> Element {
    let mut devices = use_signal(Vec::<ObservedClient>::new);
    let mut pause = use_signal(|| None::<ObservedPause>);
    let mut loaded = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let mut all = use_signal(|| true);
    let mut selected = use_signal(Vec::<IpAddr>::new);
    let mut minutes = use_signal(|| "5".to_owned());
    let mut busy = use_signal(|| false);
    let mut now = use_signal(monotonic_ms);
    let mut report = move |failure| match failure {
        FetchError::SessionRequired => on_logged_out.call(()),
        FetchError::Failed(message) => error.set(Some(message)),
    };

    use_resource(move || {
        let visible = page_visible();
        let changing = busy();
        async move {
            if !visible || changing {
                return;
            }
            loop {
                match api_client::fetch_blocking_pause().await {
                    Ok(latest) => {
                        pause.set(latest.map(|status| ObservedPause {
                            status,
                            received_at_ms: monotonic_ms(),
                        }));
                        loaded.set(true);
                    }
                    Err(failure) => report(failure),
                }
                TimeoutFuture::new(2_000).await;
            }
        }
    });
    use_resource(move || {
        let visible = page_visible();
        async move {
            if !visible {
                return;
            }
            loop {
                match api_client::fetch_clients(StatsWindow::LastWeek, None).await {
                    Ok(mut latest) => {
                        // The server sorts by activity, which would move rows while selecting.
                        latest.sort_unstable_by_key(|device| device.client);
                        devices.set(latest);
                    }
                    Err(failure) => report(failure),
                }
                TimeoutFuture::new(10_000).await;
            }
        }
    });
    use_future(move || async move {
        loop {
            now.set(monotonic_ms());
            TimeoutFuture::new(1_000).await;
        }
    });

    let duration = minutes()
        .parse::<u64>()
        .ok()
        .filter(|value| (1..=1440).contains(value));
    let active = pause();
    let submit = move |_| async move {
        let Some(minutes) = duration else {
            return;
        };
        let target = if all() {
            BlockingScope::All
        } else {
            BlockingScope::Clients(selected())
        };
        busy.set(true);
        error.set(None);
        match api_client::pause_blocking(PauseBlockingRequest {
            duration_seconds: minutes * 60,
            target,
        })
        .await
        {
            Ok(()) => {}
            Err(failure) => report(failure),
        }
        busy.set(false);
    };
    let resume = move |_| async move {
        busy.set(true);
        error.set(None);
        match api_client::resume_blocking().await {
            Ok(()) => pause.set(None),
            Err(failure) => report(failure),
        }
        busy.set(false);
    };

    rsx! {
        Card { class: "blocking-panel",
            CardHeader {
                CardTitle {
                    h2 { "Blocking" }
                }
                CardDescription {
                    if let Some(active) = &active {
                        {
                            let seconds = active.remaining_seconds(now());
                            let target = match &active.status.target {
                                BlockingScope::All => "all devices".to_owned(),
                                BlockingScope::Clients(clients) => clients
                                    .iter()
                                    .map(ToString::to_string)
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            };
                            rsx! {
                                p { class: "pause-status", role: "status",
                                    "Blocking paused for {target} · {seconds / 60}m {seconds % 60}s remaining"
                                }
                            }
                        }
                    } else if loaded() {
                        p { role: "status", "Blocking is active for all devices." }
                    } else {
                        p { "Loading blocking status…" }
                    }
                }
            }
            CardContent {
                if let Some(message) = error() {
                    div { class: "error-banner", role: "alert", "{message}" }
                }
                div { class: "blocking-controls",
                    label {
                        "Pause for"
                        select {
                            value: if all() { "all" } else { "selected" },
                            disabled: busy(),
                            onchange: move |event| all.set(event.value() == "all"),
                            option { value: "all", "All devices" }
                            option { value: "selected", "Selected devices" }
                        }
                    }
                    label {
                        "Duration (minutes)"
                        Input {
                            r#type: "number",
                            min: "1",
                            max: "1440",
                            step: "1",
                            value: minutes(),
                            disabled: busy(),
                            oninput: move |event: FormEvent| minutes.set(event.value()),
                        }
                    }
                    Button {
                        variant: ButtonVariant::Outline,
                        disabled: busy() || !loaded() || duration.is_none() || (!all() && selected().is_empty()),
                        onclick: submit,
                        if active.is_some() {
                            "Replace pause"
                        } else {
                            "Pause blocking"
                        }
                    }
                    if active.is_some() {
                        Button { disabled: busy(), onclick: resume, "Resume blocking now" }
                    }
                }
                if !all() {
                    fieldset { class: "device-picker", disabled: busy(),
                        legend { "Devices seen in the last 7 days" }
                        if devices().is_empty() {
                            p { class: "empty", "No devices seen yet." }
                        }
                        for device in devices() {
                            label { key: "{device.client}",
                                input {
                                    r#type: "checkbox",
                                    checked: selected().contains(&device.client),
                                    onchange: move |event| {
                                        selected
                                            .with_mut(|clients| {
                                                clients.retain(|client| *client != device.client);
                                                if event.checked() {
                                                    clients.push(device.client);
                                                }
                                            })
                                    },
                                }
                                "{client_name(device.client, device.name.as_deref())}"
                            }
                        }
                    }
                }
                p { class: "muted blocking-hint",
                    "A new pause replaces the current pause. Devices are identified by IP; select each address a device uses. Restarting the server ends the pause. Cached DNS answers on devices may take time to expire."
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_uses_elapsed_time_independent_of_clock_origin() {
        for received_at_ms in [0.0, 3_600_000.0, 1_700_000_000_000.0] {
            let pause = ObservedPause {
                status: BlockingPause {
                    target: BlockingScope::All,
                    remaining_ms: 60_000,
                },
                received_at_ms,
            };
            assert_eq!(pause.remaining_seconds(received_at_ms), 60);
            assert_eq!(pause.remaining_seconds(received_at_ms + 1_001.0), 59);
            assert_eq!(pause.remaining_seconds(received_at_ms + 59_999.0), 1);
            assert_eq!(pause.remaining_seconds(received_at_ms + 60_000.0), 0);
            assert_eq!(pause.remaining_seconds(received_at_ms + 3_600_000.0), 0);
        }
    }

    #[test]
    fn a_tick_before_the_latest_response_does_not_extend_the_countdown() {
        let pause = ObservedPause {
            status: BlockingPause {
                target: BlockingScope::All,
                remaining_ms: 60_000,
            },
            received_at_ms: 1_500.0,
        };
        assert_eq!(pause.remaining_seconds(1_000.0), 60);
    }
}
