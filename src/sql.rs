//! Dynamic SQL helpers: identifier validation and quoting, driver-native placeholders, and a
//! statement builder that keeps SQL text and bindings together.
//!
//! Table names can't be bound as parameters, so every identifier that reaches SQL text is validated
//! against a strict pattern and quoted. Values are always bound.

use laravel::db::{Driver, Row, Value};
use laravel::time::Timestamp;
use serde_json::Value as Json;

use crate::error::SubscriptionError;

/// The longest identifier accepted.
pub const MAX_IDENTIFIER_LEN: usize = 63;

/// Validate an identifier: ASCII letters, digits and `_`, starting with a letter or `_`.
///
/// # Errors
///
/// Returns [`SubscriptionError::Config`] when the name doesn't match.
pub fn validate_identifier(name: &str) -> Result<&str, SubscriptionError> {
    let valid_start = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    let valid_rest = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid_start && valid_rest && name.len() <= MAX_IDENTIFIER_LEN {
        Ok(name)
    } else {
        Err(SubscriptionError::Config(format!(
            "`{name}` is not a valid SQL identifier"
        )))
    }
}

/// Validate, then quote an identifier for `driver`.
///
/// # Errors
///
/// Returns [`SubscriptionError::Config`] when the name doesn't validate.
pub fn quote(driver: Driver, name: &str) -> Result<String, SubscriptionError> {
    validate_identifier(name)?;
    Ok(match driver {
        Driver::MySql | Driver::MariaDb => format!("`{name}`"),
        _ => format!("\"{name}\""),
    })
}

/// SQL text plus its bindings, with driver-native placeholders.
pub(crate) struct Statement {
    pub(crate) sql: String,
    pub(crate) bindings: Vec<Value<'static>>,
    driver: Driver,
    next: usize,
}

impl Statement {
    pub(crate) fn new(driver: Driver) -> Self {
        Self {
            sql: String::new(),
            bindings: Vec::new(),
            driver,
            next: 0,
        }
    }

    /// Append trusted SQL text (built only from validated identifiers and keywords).
    pub(crate) fn push(&mut self, sql: &str) -> &mut Self {
        self.sql.push_str(sql);
        self
    }

    /// Append a placeholder bound to `value`.
    pub(crate) fn bind(&mut self, value: impl Into<Value<'static>>) -> &mut Self {
        self.next += 1;
        match self.driver {
            Driver::Postgres => self.sql.push_str(&format!("${}", self.next)),
            _ => self.sql.push('?'),
        }
        self.bindings.push(value.into());
        self
    }

    /// Append `(?, ?, ?)` for `values`.
    pub(crate) fn bind_list(
        &mut self,
        values: impl IntoIterator<Item = Value<'static>>,
    ) -> &mut Self {
        self.push("(");
        for (index, value) in values.into_iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.bind(value);
        }
        self.push(")")
    }

    pub(crate) fn driver(&self) -> Driver {
        self.driver
    }

    /// The text and bindings for a [`laravel::db::Query`].
    pub(crate) fn into_parts(self) -> (laravel::db::AssertSqlSafe<String>, Vec<Value<'static>>) {
        (laravel::db::AssertSqlSafe(self.sql), self.bindings)
    }
}

/// Bind a JSON value the way the driver stores JSON (text on SQLite).
pub(crate) fn json_value(driver: Driver, value: &Json) -> Value<'static> {
    match driver {
        Driver::Sqlite => Value::Text(Some(value.to_string().into())),
        _ => Value::json(value.clone()),
    }
}

/// A nullable timestamp binding.
pub(crate) fn ts(value: Option<Timestamp>) -> Value<'static> {
    Value::Timestamp(value)
}

/// A nullable text binding.
pub(crate) fn text(value: Option<&str>) -> Value<'static> {
    Value::Text(value.map(|v| v.to_owned().into()))
}

/// A nullable integer binding.
pub(crate) fn int(value: Option<i64>) -> Value<'static> {
    Value::BigInteger(value)
}

/// A boolean binding.
pub(crate) fn boolean(value: bool) -> Value<'static> {
    Value::Boolean(Some(value))
}

/// Decode a JSON column (JSON on PostgreSQL and MySQL, text on SQLite); `Null` when absent.
pub(crate) fn get_json(row: &Row, column: &str) -> Json {
    if let Ok(Some(value)) = row.try_get::<Option<Json>>(column) {
        // Some drivers hand back JSON text as a JSON string.
        if let Json::String(text) = &value
            && let Ok(parsed) = serde_json::from_str::<Json>(text)
        {
            return parsed;
        }
        return value;
    }
    row.try_get::<Option<String>>(column)
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Json::Null)
}

/// Decode a JSON column into `T`, or `T::default()`.
pub(crate) fn get_json_as<T: serde::de::DeserializeOwned + Default>(row: &Row, column: &str) -> T {
    serde_json::from_value(get_json(row, column)).unwrap_or_default()
}

/// Decode a boolean that may be stored as an integer.
pub(crate) fn get_bool(row: &Row, column: &str) -> Result<bool, laravel::Error> {
    match row.try_get::<bool>(column) {
        Ok(value) => Ok(value),
        Err(_) => Ok(row.try_get::<i64>(column)? != 0),
    }
}

/// Decode a nullable timestamp.
pub(crate) fn get_ts(row: &Row, column: &str) -> Result<Option<Timestamp>, laravel::Error> {
    row.try_get::<Option<Timestamp>>(column)
}

/// Decode a non-null timestamp.
pub(crate) fn get_ts_req(row: &Row, column: &str) -> Result<Timestamp, laravel::Error> {
    row.try_get::<Timestamp>(column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_validated_strictly() {
        assert!(validate_identifier("subs_plans").is_ok());
        assert!(validate_identifier("1x").is_err());
        assert!(validate_identifier("a;drop").is_err());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier(&"a".repeat(64)).is_err());
        assert_eq!(quote(Driver::Postgres, "t").unwrap(), "\"t\"");
        assert_eq!(quote(Driver::MySql, "t").unwrap(), "`t`");
    }

    #[test]
    fn placeholders_follow_the_driver() {
        let mut pg = Statement::new(Driver::Postgres);
        pg.push("a = ")
            .bind(1_i64)
            .push(" AND b IN ")
            .bind_list([int(Some(2)), int(Some(3))]);
        assert_eq!(pg.sql, "a = $1 AND b IN ($2, $3)");
        let mut lite = Statement::new(Driver::Sqlite);
        lite.push("a = ")
            .bind(1_i64)
            .push(", b = ")
            .bind("x".to_owned());
        assert_eq!(lite.sql, "a = ?, b = ?");
        assert_eq!(lite.bindings.len(), 2);
        assert_eq!(lite.driver(), Driver::Sqlite);
    }
}
