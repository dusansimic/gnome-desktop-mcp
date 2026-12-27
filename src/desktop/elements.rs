//! Widgets of a desktop: searching, and aiming the pointer at one.
//!
//! An element is looked up again every time it is used, so a widget that moved is still hit.
//! After the lookup the window list is read once more; if a window moved meanwhile, the
//! lookup is repeated once.

use std::future::Future;
use std::time::Duration;

use super::Desktop;
use crate::error::{Error, Result};
use crate::input::{Button, Modifier, Scroll};
use crate::mutter::Monitor;
use crate::ui::geometry::{self, same_places};
use crate::ui::{Element, FindOptions, Found, Limits, Query, Target};

/// Where to put the pointer: at a point, or on an element.
#[derive(Debug, Clone, PartialEq)]
pub enum Spot {
    /// Logical pixels, or pixels of a screenshot with `shot_id`.
    Point {
        x: f64,
        y: f64,
        shot_id: Option<u64>,
    },
    Element(Target),
}

/// A point to put the pointer on, and the element it belongs to, if any.
#[derive(Debug, Clone)]
pub struct Aimed {
    pub at: (f64, f64),
    pub element: Option<Element>,
}

/// Where the pointer ended up after a click, move, drag or scroll, and the element it was
/// aimed at, if any.
#[derive(Debug, Clone)]
pub struct Clicked {
    pub at: (i32, i32),
    pub element: Option<Element>,
}

impl Desktop {
    /// Runs a call that ends with `desktop_closed` when the desktop dies meanwhile.
    pub(crate) async fn alive<T>(&self, call: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.wait_closed() => Err(Error::DesktopClosed),
            result = call => result,
        }
    }

    pub fn ui(&self) -> &crate::ui::Ui {
        &self.ui
    }

    /// Looks for elements, see [`crate::ui::Ui::search`]. Dropping the future stops the
    /// search.
    pub async fn ui_find(&self, query: &Query, options: &FindOptions) -> Result<Found> {
        self.ensure_accessibility().await?;
        self.alive(self.ui.search(query, options, &Limits::default()))
            .await
    }

    fn monitor_list(&self) -> Vec<Monitor> {
        self.monitors().iter().map(|s| s.monitor.clone()).collect()
    }

    /// The point to click on an element, found now. Fails with `element_not_found`,
    /// `element_ambiguous`, `element_gone` or `element_not_clickable`.
    pub async fn aim_element(&self, target: &Target) -> Result<Aimed> {
        self.ensure_accessibility().await?;
        self.alive(self.aim_element_with(target, &Limits::default()))
            .await
    }

    async fn aim_element_with(&self, target: &Target, limits: &Limits) -> Result<Aimed> {
        let monitors = self.monitor_list();
        for _ in 0..2 {
            let located = self.ui.locate(target, limits).await?;
            let element = located.element;
            let aim = geometry::Target {
                showing: element.showing(),
                rect: element.rect,
                surface: element.surface,
                windows: &located.windows,
                monitors: &monitors,
            };
            let point = geometry::click_point(&aim).map_err(|why| {
                Error::ElementNotClickable(format!("{} {:?}: {why}", element.role, element.name))
            })?;
            // The rectangle was worked out with the window list of the lookup.
            let now = self.windows().await?;
            let ids: Vec<u64> = element
                .window_id
                .into_iter()
                .chain(element.surface)
                .collect();
            if same_places(&located.windows, &now, &ids) {
                return Ok(Aimed {
                    at: (f64::from(point.0), f64::from(point.1)),
                    element: Some(element),
                });
            }
        }
        Err(Error::ElementNotClickable(
            "its window keeps moving".to_owned(),
        ))
    }

    /// The point of a [`Spot`].
    pub async fn aim(&self, spot: &Spot) -> Result<Aimed> {
        match spot {
            Spot::Point { x, y, shot_id } => Ok(Aimed {
                at: self.point(*x, *y, *shot_id)?,
                element: None,
            }),
            Spot::Element(target) => self.aim_element(target).await,
        }
    }

    /// Clicks on a [`Spot`]: at its point, or in the middle of the element.
    pub async fn click_spot(
        &self,
        spot: &Spot,
        button: Button,
        count: u32,
        modifiers: &[Modifier],
    ) -> Result<Clicked> {
        let aimed = self.aim(spot).await?;
        let (x, y) = aimed.at;
        let at = self.input().click(x, y, button, count, modifiers).await?;
        Ok(Clicked {
            at,
            element: aimed.element,
        })
    }

    /// Moves the pointer to a [`Spot`], jumping or over `duration`.
    pub async fn move_spot(&self, spot: &Spot, duration: Option<Duration>) -> Result<Clicked> {
        let aimed = self.aim(spot).await?;
        let (x, y) = aimed.at;
        let at = self.input().move_pointer(x, y, duration).await?;
        Ok(Clicked {
            at,
            element: aimed.element,
        })
    }

    /// Presses a button at `from`, moves to `to` over `duration` and releases it. The
    /// element in the result is the one at `to`.
    pub async fn drag_spots(
        &self,
        from: &Spot,
        to: &Spot,
        button: Button,
        duration: Duration,
    ) -> Result<Clicked> {
        let from = self.aim(from).await?;
        let to = self.aim(to).await?;
        let at = self.input().drag(from.at, to.at, button, duration).await?;
        Ok(Clicked {
            at,
            element: to.element,
        })
    }

    /// Turns the wheel, after moving the pointer to `spot` if there is one.
    pub async fn scroll_spot(&self, spot: Option<&Spot>, amount: Scroll) -> Result<Clicked> {
        let aimed = match spot {
            Some(spot) => Some(self.aim(spot).await?),
            None => None,
        };
        let at = self
            .input()
            .scroll(aimed.as_ref().map(|a| a.at), amount)
            .await?;
        Ok(Clicked {
            at,
            element: aimed.and_then(|a| a.element),
        })
    }
}
