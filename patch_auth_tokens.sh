sed -i -e 's/bearer_token.to_string()/bearer_token.as_str().to_string()/g' crates/flowd-proto-grpc/src/lib.rs
