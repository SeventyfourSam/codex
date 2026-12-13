//! Explicit fork catalog refreshes with compatibility for an unmodified remote server.

use crate::app_server_session::ThreadParamsMode;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::CustomModelRefreshParams;
use codex_app_server_protocol::CustomModelRefreshPurpose;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::ModelListResponse;
use codex_app_server_protocol::RequestId;

pub(crate) fn discover_startup_provider(mode: ThreadParamsMode, explicit: bool) -> bool {
    // The embedded server already has the launch config as its default.
    mode != ThreadParamsMode::Embedded || explicit
}

pub(crate) async fn list_request(
    handle: &AppServerRequestHandle,
    request_id: RequestId,
    model_provider: Option<String>,
    purpose: CustomModelRefreshPurpose,
) -> Result<ModelListResponse, TypedRequestError> {
    // Hosted sessions expose the upstream catalog; custom refreshes belong to our server.
    if model_provider.is_none() && !matches!(handle, AppServerRequestHandle::Cloud(_)) {
        let result = handle
            .request_typed(ClientRequest::CustomModelRefresh {
                request_id: request_id.clone(),
                params: CustomModelRefreshParams {
                    purpose,
                    include_hidden: true,
                },
            })
            .await;
        if !result.as_ref().is_err_and(is_unsupported_method) {
            return result;
        }
    }
    handle
        .request_typed(ClientRequest::ModelList {
            request_id,
            params: ModelListParams {
                cursor: None,
                limit: None,
                include_hidden: Some(true),
                model_provider,
            },
        })
        .await
}

fn is_unsupported_method(error: &TypedRequestError) -> bool {
    matches!(error, TypedRequestError::Server { source, .. }
        if source.code == -32601
        || (source.code == -32600
            && source.message.contains("unknown variant `custom/modelRefresh`")))
}
