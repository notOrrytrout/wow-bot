use crate::Route;
use wow_domain::Vec3;

#[derive(Clone, Debug, PartialEq)]
pub enum NavigationError {
    InvalidCoordinate,
    MissingNavigationData,
    Detour(crate::detour::NavigationError),
    NavigationDataError(String),
    EmptyRoute,
    RouteCursorMissing,
    VerticalOnlyMovement,
    ProjectionTooFar,
    MissingRouteSurface,
    NonGroundSurface,
    LocalGeometryUnavailable,
    LocalGeometryBlocked,
    LocalGeometryUnknown,
    LocalGeometryStale,
    /// A currently observed ground effect invalidated the planned route.
    /// This is transient, not a persistent navigation/path failure.
    ObservedGroundEffect,
    FloorDiscontinuity,
    RetryExhausted,
    RoutePlannerBusy,
    RoutePlanningCancelled,
    RoutePlanningDeadlineExceeded,
}

impl From<anyhow::Error> for NavigationError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<crate::detour::NavigationError>() {
            Ok(cause) => Self::Detour(cause),
            Err(other) => Self::NavigationDataError(format!("{other:#}")),
        }
    }
}

impl NavigationError {
    /// Only persistent path failures count against a target's reachability.
    pub fn is_path_failure(&self) -> bool {
        use crate::detour::NavigationError as Cause;
        matches!(
            self,
            Self::Detour(
                Cause::Disconnected { .. }
                    | Cause::NoNearbyPolygon { .. }
                    | Cause::NoRoute { .. }
                    | Cause::SearchLimit { .. }
                    | Cause::StartSurfaceMismatch { .. }
            ) | Self::EmptyRoute
                | Self::VerticalOnlyMovement
                | Self::ProjectionTooFar
                | Self::NonGroundSurface
                | Self::LocalGeometryBlocked
                | Self::FloorDiscontinuity
        )
    }
}

pub trait RoutePlanner: Send + Sync {
    fn plan(&self, from: Vec3, to: Vec3) -> Result<Route, NavigationError>;
}

#[derive(Clone, Debug, Default)]
pub struct DirectPlanner {
    pub navigation_data_available: bool,
}
impl RoutePlanner for DirectPlanner {
    fn plan(&self, from: Vec3, to: Vec3) -> Result<Route, NavigationError> {
        if !from.is_finite() || !to.is_finite() {
            return Err(NavigationError::InvalidCoordinate);
        }
        if !self.navigation_data_available {
            return Err(NavigationError::MissingNavigationData);
        }
        Ok(Route::direct(from, to))
    }
}
