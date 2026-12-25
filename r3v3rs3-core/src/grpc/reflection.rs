//! Client queries and parsers for the standard gRPC Server Reflection protocol.

use super::proto::{
    decode_framed_grpc_message, encode_framed_grpc_message, read_length_delimited, read_varint,
    write_string_field,
};
use bytes::Bytes;
use r3v3rs3_api::grpc::{GrpcMethodInfo, GrpcServiceInfo};
use std::collections::HashMap;

pub const REFLECTION_V1: &str = "grpc.reflection.v1.ServerReflection";
pub const REFLECTION_V1ALPHA: &str = "grpc.reflection.v1alpha.ServerReflection";
pub const REFLECTION_METHOD: &str = "ServerReflectionInfo";

/// Encodes a `ServerReflectionRequest` requesting all service names (`list_services = "*"`).
pub fn build_list_services_request() -> Bytes {
    let mut payload = Vec::new();
    write_string_field(&mut payload, 7, "*");
    encode_framed_grpc_message(&payload)
}

/// Encodes a `ServerReflectionRequest` requesting descriptors containing `symbol`.
pub fn build_file_by_symbol_request(symbol: &str) -> Bytes {
    let mut payload = Vec::new();
    write_string_field(&mut payload, 4, symbol);
    encode_framed_grpc_message(&payload)
}

fn read_string_field_at(data: &[u8], offset: &mut usize) -> Option<String> {
    let bytes = read_length_delimited(data, offset)?;
    Some(std::str::from_utf8(bytes).ok()?.to_string())
}

fn parse_service_response(data: &[u8]) -> Option<String> {
    let mut offset = 0;
    while offset < data.len() {
        let tag = read_varint(data, &mut offset)?;
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;

        if field_num == 1 && wire_type == 2 {
            return read_string_field_at(data, &mut offset);
        }
        skip_field(data, &mut offset, wire_type)?;
    }
    None
}

fn parse_list_services_response(data: &[u8]) -> Vec<String> {
    let mut services = Vec::new();
    let mut offset = 0;

    while offset < data.len() {
        let Some(tag) = read_varint(data, &mut offset) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;

        if field_num == 1 && wire_type == 2 {
            let Some(service) = read_length_delimited(data, &mut offset) else {
                break;
            };
            if let Some(svc) = parse_service_response(service)
                && svc != REFLECTION_V1
                && svc != REFLECTION_V1ALPHA
            {
                services.push(svc);
            }
        } else if !skip_field_bool(data, &mut offset, wire_type) {
            break;
        }
    }
    services
}

/// Parses service names from a framed gRPC `ServerReflectionResponse`.
pub fn parse_services_from_reflection_response(buf: &[u8]) -> Vec<String> {
    let Some((_, payload)) = decode_framed_grpc_message(buf) else {
        return Vec::new();
    };

    let mut offset = 0;
    while offset < payload.len() {
        let Some(tag) = read_varint(payload, &mut offset) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;

        if field_num == 5 && wire_type == 2 {
            return read_length_delimited(payload, &mut offset)
                .map(parse_list_services_response)
                .unwrap_or_default();
        } else if !skip_field_bool(payload, &mut offset, wire_type) {
            break;
        }
    }
    Vec::new()
}

fn skip_field_bool(data: &[u8], offset: &mut usize, wire_type: u8) -> bool {
    skip_field(data, offset, wire_type).is_some()
}

fn skip_field(data: &[u8], offset: &mut usize, wire_type: u8) -> Option<()> {
    match wire_type {
        0 => {
            read_varint(data, offset)?;
            Some(())
        }
        1 => {
            if *offset + 8 <= data.len() {
                *offset += 8;
                Some(())
            } else {
                None
            }
        }
        2 => {
            read_length_delimited(data, offset)?;
            Some(())
        }
        5 => {
            if *offset + 4 <= data.len() {
                *offset += 4;
                Some(())
            } else {
                None
            }
        }
        _ => None,
    }
}

pub type ProtoFieldInfo = (String, u32, String);
pub type ProtoMessageSchema = (String, Vec<ProtoFieldInfo>);

/// Structure extracted from a `FileDescriptorProto`.
#[derive(Debug, Default)]
pub struct ParsedFileDescriptor {
    pub package: String,
    pub services: Vec<GrpcServiceInfo>,
    pub message_fields: HashMap<String, Vec<ProtoFieldInfo>>,
}

#[derive(Default)]
struct MethodFields {
    name: String,
    input_type: String,
    output_type: String,
    client_streaming: bool,
    server_streaming: bool,
}

fn handle_method_field(
    data: &[u8],
    offset: &mut usize,
    tag: u64,
    fields: &mut MethodFields,
) -> Option<()> {
    let field_num = (tag >> 3) as u32;
    let wire_type = (tag & 0x07) as u8;
    match (field_num, wire_type) {
        (1, 2) => fields.name = read_string_field_at(data, offset)?,
        (2, 2) => fields.input_type = read_string_field_at(data, offset)?,
        (3, 2) => fields.output_type = read_string_field_at(data, offset)?,
        (5, 0) => fields.client_streaming = read_varint(data, offset)? != 0,
        (6, 0) => fields.server_streaming = read_varint(data, offset)? != 0,
        _ => skip_field(data, offset, wire_type)?,
    }
    Some(())
}

fn build_method_info(fields: MethodFields, package: &str, service: &str) -> Option<GrpcMethodInfo> {
    if fields.name.is_empty() {
        return None;
    }
    let full_service = if package.is_empty() {
        service.to_string()
    } else {
        format!("{package}.{service}")
    };
    let full_name = format!("/{full_service}/{}", fields.name);

    Some(GrpcMethodInfo {
        name: fields.name,
        full_name,
        input_type: fields.input_type,
        output_type: fields.output_type,
        client_streaming: fields.client_streaming,
        server_streaming: fields.server_streaming,
        sample_request_json: None,
    })
}

fn parse_method_descriptor(data: &[u8], package: &str, service: &str) -> Option<GrpcMethodInfo> {
    let mut fields = MethodFields::default();
    let mut offset = 0;
    while offset < data.len() {
        let tag = read_varint(data, &mut offset)?;
        handle_method_field(data, &mut offset, tag, &mut fields)?;
    }
    build_method_info(fields, package, service)
}

fn handle_service_field(
    data: &[u8],
    offset: &mut usize,
    tag: u64,
    package: &str,
    name: &mut String,
    methods: &mut Vec<GrpcMethodInfo>,
) -> Option<()> {
    let field_num = (tag >> 3) as u32;
    let wire_type = (tag & 0x07) as u8;
    match (field_num, wire_type) {
        (1, 2) => *name = read_string_field_at(data, offset)?,
        (2, 2) => {
            let method = read_length_delimited(data, offset)?;
            if let Some(m) = parse_method_descriptor(method, package, name) {
                methods.push(m);
            }
        }
        _ => skip_field(data, offset, wire_type)?,
    }
    Some(())
}

fn parse_service_descriptor(data: &[u8], package: &str) -> Option<GrpcServiceInfo> {
    let mut name = String::new();
    let mut methods = Vec::new();

    let mut offset = 0;
    while offset < data.len() {
        let tag = read_varint(data, &mut offset)?;
        handle_service_field(data, &mut offset, tag, package, &mut name, &mut methods)?;
    }

    if name.is_empty() {
        return None;
    }

    let full_name = if package.is_empty() {
        name
    } else {
        format!("{package}.{name}")
    };
    Some(GrpcServiceInfo {
        name: full_name,
        methods,
    })
}

fn handle_field_tag(
    data: &[u8],
    offset: &mut usize,
    tag: u64,
    name: &mut String,
    number: &mut u32,
    type_name: &mut String,
) -> Option<()> {
    let field_num = (tag >> 3) as u32;
    let wire_type = (tag & 0x07) as u8;
    match (field_num, wire_type) {
        (1, 2) => *name = read_string_field_at(data, offset)?,
        (3, 0) => *number = read_varint(data, offset)? as u32,
        (6, 2) => *type_name = read_string_field_at(data, offset)?,
        _ => skip_field(data, offset, wire_type)?,
    }
    Some(())
}

fn parse_field_descriptor(data: &[u8]) -> Option<ProtoFieldInfo> {
    let mut name = String::new();
    let mut number = 0u32;
    let mut type_name = String::new();

    let mut offset = 0;
    while offset < data.len() {
        let tag = read_varint(data, &mut offset)?;
        handle_field_tag(
            data,
            &mut offset,
            tag,
            &mut name,
            &mut number,
            &mut type_name,
        )?;
    }

    if name.is_empty() {
        None
    } else {
        Some((name, number, type_name))
    }
}

fn parse_message_descriptor(data: &[u8]) -> Option<ProtoMessageSchema> {
    let mut name = String::new();
    let mut fields = Vec::new();

    let mut offset = 0;
    while offset < data.len() {
        let tag = read_varint(data, &mut offset)?;
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;

        match (field_num, wire_type) {
            (1, 2) => name = read_string_field_at(data, &mut offset)?,
            (2, 2) => {
                let field = read_length_delimited(data, &mut offset)?;
                if let Some(f) = parse_field_descriptor(field) {
                    fields.push(f);
                }
            }
            _ => skip_field(data, &mut offset, wire_type)?,
        }
    }

    if name.is_empty() {
        None
    } else {
        Some((name, fields))
    }
}

fn handle_file_proto_item(
    data: &[u8],
    offset: &mut usize,
    tag: u64,
    result: &mut ParsedFileDescriptor,
) -> Option<()> {
    let field_num = (tag >> 3) as u32;
    let wire_type = (tag & 0x07) as u8;

    match (field_num, wire_type) {
        (2, 2) => {
            result.package = read_string_field_at(data, offset)?;
        }
        (4, 2) => {
            let message = read_length_delimited(data, offset)?;
            if let Some((msg, flds)) = parse_message_descriptor(message) {
                result.message_fields.insert(msg, flds);
            }
        }
        (6, 2) => {
            let service = read_length_delimited(data, offset)?;
            if let Some(svc) = parse_service_descriptor(service, &result.package) {
                result.services.push(svc);
            }
        }
        _ => skip_field(data, offset, wire_type)?,
    }
    Some(())
}

/// The length-delimited values of field `field` at the top level of a protobuf message.
fn length_delimited_fields(data: &[u8], field: u32) -> Vec<&[u8]> {
    let mut values = Vec::new();
    let mut offset = 0;
    while let Some(tag) = read_varint(data, &mut offset) {
        let wire_type = (tag & 0x07) as u8;
        let start = offset;
        if skip_field(data, &mut offset, wire_type).is_none() {
            break;
        }
        if (tag >> 3) as u32 == field && wire_type == 2 {
            let mut inner = start;
            let _len = read_varint(data, &mut inner);
            values.push(&data[inner..offset]);
        }
    }
    values
}

/// The serialized `FileDescriptorProto`s of a `ServerReflectionResponse` payload: field 4
/// (`file_descriptor_response`) holds them as its repeated field 1 (`file_descriptor_proto`).
pub fn file_descriptors_from_reflection_response(payload: &[u8]) -> Vec<&[u8]> {
    length_delimited_fields(payload, 4)
        .into_iter()
        .flat_map(|response| length_delimited_fields(response, 1))
        .collect()
}

/// Parses a serialized `FileDescriptorProto` into services and message field definitions.
pub fn parse_file_descriptor_proto(data: &[u8]) -> ParsedFileDescriptor {
    let mut result = ParsedFileDescriptor::default();
    let mut offset = 0;

    while offset < data.len() {
        let Some(tag) = read_varint(data, &mut offset) else {
            break;
        };
        if handle_file_proto_item(data, &mut offset, tag, &mut result).is_none() {
            break;
        }
    }

    result
}

/// Generates a sample JSON template for a given input message type name.
pub fn generate_sample_json(
    input_type: &str,
    message_fields: &HashMap<String, Vec<ProtoFieldInfo>>,
) -> String {
    let type_key = input_type.rsplit('.').next().unwrap_or(input_type);
    if let Some(fields) = message_fields.get(type_key) {
        let mut map = serde_json::Map::new();
        for (field_name, _, _) in fields {
            map.insert(
                field_name.clone(),
                serde_json::Value::String("example".to_string()),
            );
        }
        serde_json::to_string_pretty(&serde_json::Value::Object(map))
            .unwrap_or_else(|_| "{}".to_string())
    } else {
        "{}".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::super::proto::{write_bytes_field, write_tag, write_varint};
    use super::*;

    /// `prefix`, then field `field` whose length does not fit into the message.
    fn with_hostile_length(prefix: &[u8], field: u32, len: u64) -> Vec<u8> {
        let mut message = prefix.to_vec();
        write_tag(&mut message, field, 2);
        write_varint(&mut message, len);
        message.extend_from_slice(b"abc");
        message
    }

    /// The reflection answer of an upstream server is hostile input: a length that does not fit
    /// into the message must end the parsing at every level, and must not overflow.
    #[test]
    fn a_hostile_length_ends_the_reflection_parsing() {
        for len in [4, i64::MAX as u64, u64::MAX - 2, u64::MAX] {
            let service = with_hostile_length(&[], 1, len);
            let mut list = Vec::new();
            write_bytes_field(&mut list, 1, &service);
            for response in [
                with_hostile_length(&[], 5, len),
                with_hostile_length(&[], 9, len),
                {
                    let mut response = Vec::new();
                    write_bytes_field(&mut response, 5, &with_hostile_length(&list, 1, len));
                    response
                },
            ] {
                let framed = encode_framed_grpc_message(&response);
                assert!(parse_services_from_reflection_response(&framed).is_empty());
                assert!(file_descriptors_from_reflection_response(&response).is_empty());
            }
        }
    }

    /// The same for the file descriptor: the part before the hostile length stays readable.
    #[test]
    fn a_hostile_length_ends_the_descriptor_parsing() {
        for len in [4, i64::MAX as u64, u64::MAX - 2, u64::MAX] {
            let mut package = Vec::new();
            write_string_field(&mut package, 2, "demo");
            for field in [4, 6, 9] {
                let mut nested = package.clone();
                write_bytes_field(&mut nested, field, &with_hostile_length(&[], 2, len));
                for file in [with_hostile_length(&package, field, len), nested] {
                    let parsed = parse_file_descriptor_proto(&file);
                    assert_eq!(parsed.package, "demo");
                    assert!(parsed.services.is_empty());
                    assert!(parsed.message_fields.is_empty());
                }
            }
        }
    }

    #[test]
    fn test_build_list_services_request() {
        let req = build_list_services_request();
        assert!(req.len() >= 5);
        let (flag, payload) = decode_framed_grpc_message(&req).unwrap();
        assert_eq!(flag, 0);
        assert_eq!(payload, &[0x3a, 0x01, b'*']);
    }

    #[test]
    fn test_build_file_by_symbol_request() {
        let req = build_file_by_symbol_request("helloworld.Greeter");
        let (_, payload) = decode_framed_grpc_message(&req).unwrap();
        assert_eq!(payload[0], (4 << 3) | 2);
    }
}
