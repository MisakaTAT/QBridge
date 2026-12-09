//! QQ 平台能力扩展动作：自定义菜单、交互面板与素材库图片管理。

use super::optional_u32;
use crate::{
    bridge::{Bridge, media, send},
    error::ActionError,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize)]
struct PanelTarget {
    panel_id: String,
    #[serde(flatten)]
    target: Map<String, Value>,
}

impl PanelTarget {
    fn parse(params: Map<String, Value>) -> Result<Self, ActionError> {
        serde_json::from_value::<Self>(Value::Object(params))
            .ok()
            .filter(|request| !request.panel_id.is_empty())
            .ok_or_else(|| ActionError::BadParam("panel_id is required".into()))
    }
}

pub(super) async fn set_custom_menu(
    bridge: &Bridge,
    mut params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let body = params
        .remove("menu")
        .map(|menu| serde_json::json!({"menu": menu}))
        .ok_or_else(|| ActionError::BadParam("menu is required".into()))?;
    Ok(bridge.qq.put_custom_menu(&body).await?)
}

pub(super) async fn panel_list(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .filter(|scope| !scope.is_empty())
        .ok_or_else(|| ActionError::BadParam("scope is required".into()))?;
    Ok(bridge
        .qq
        .panels(
            scope,
            params.get("cursor").and_then(Value::as_str),
            optional_u32(&params, "limit")?,
        )
        .await?)
}

pub(super) async fn panel(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let request = PanelTarget::parse(params)?;
    Ok(bridge.qq.panel(&request.panel_id).await?)
}

pub(super) async fn set_panel(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let mut request = PanelTarget::parse(params)?;
    let body = request
        .target
        .remove("panel")
        .map(|panel| serde_json::json!({"panel": panel}))
        .ok_or_else(|| ActionError::BadParam("panel is required".into()))?;
    Ok(bridge.qq.update_panel(&request.panel_id, &body).await?)
}

pub(super) async fn delete_panel(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let request = PanelTarget::parse(params)?;
    bridge.qq.delete_panel(&request.panel_id).await?;
    Ok(Value::Null)
}

pub(super) async fn set_panel_target(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let request = PanelTarget::parse(params)?;
    bridge
        .qq
        .set_panel_target(&request.panel_id, &Value::Object(request.target))
        .await?;
    Ok(Value::Null)
}

pub(super) async fn media_image_list(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let cursor = params.get("cursor").and_then(Value::as_str);
    Ok(bridge.qq.media_images(cursor).await?)
}

pub(super) async fn delete_media_image(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let image_id = params
        .get("image_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ActionError::BadParam("image_id is required".into()))?;
    bridge.media.delete_material(image_id).await?;
    Ok(Value::Null)
}

pub(super) async fn upload_media_image(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let file = params
        .get("file")
        .and_then(Value::as_str)
        .filter(|file| !file.is_empty())
        .ok_or_else(|| ActionError::BadParam("file is required".into()))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty());
    let uploaded = if media::is_http_url(file) {
        bridge.media.upload_material_url(file, name).await?
    } else if let Some(encoded) = file.strip_prefix("base64://") {
        let data = STANDARD.decode(encoded).map_err(|error| {
            ActionError::BadParam(format!("invalid media image base64: {error}"))
        })?;
        bridge
            .media
            .upload_material_bytes(data.into(), name)
            .await?
    } else if file.starts_with("file://") {
        let path = send::parse_file_uri(file)?;
        let file_name = name
            .or_else(|| path.file_name().and_then(|name| name.to_str()))
            .unwrap_or("image.png");
        bridge.media.upload_material_file(&path, file_name).await?
    } else {
        return Err(ActionError::BadParam(
            "upload_media_image file must use HTTP(S), base64:// or file://".into(),
        ));
    };
    Ok(serde_json::to_value(uploaded).unwrap_or(Value::Null))
}
